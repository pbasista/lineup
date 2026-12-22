//! Linux CEC follower for TV power, remote and deck commands.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    fs::File,
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use tokio::sync::mpsc::{self, Sender};

use super::{
    linux::{READ, WRITE, c_string, ioctl, numbered},
    node_status, open_node,
};

const PHYS_ADDR: u32 = 1 << 0;
const LOG_ADDRS: u32 = 1 << 1;
const TRANSMIT: u32 = 1 << 2;
const CONFIG_FAILED: u32 = 1 << 3;
const PLAYBACK_MASK: u16 = (1 << 4) | (1 << 8) | (1 << 11);
const NAME: &[u8] = b"LineUp";
// Hold both exclusive roles across adapter-wide configuration changes.
const FOLLOWER: u32 = 0x22; // CEC_MODE_EXCL_INITIATOR | CEC_MODE_EXCL_FOLLOWER
const HOLD_TIMEOUT_NS: u64 = 550_000_000; // CEC 1.4 follower safety timeout.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

const TV: u8 = 0;
const BROADCAST: u8 = 15; // Also the unregistered address when used as initiator.
const INVALID_PHYSICAL: u16 = u16::MAX;
const FEATURE_ABORT: u8 = 0x00;
const IMAGE_VIEW_ON: u8 = 0x04;
const GIVE_DECK_STATUS: u8 = 0x1a;
const STANDBY: u8 = 0x36;
const PLAY: u8 = 0x41;
const DECK_CONTROL: u8 = 0x42;
const USER_CONTROL_PRESSED: u8 = 0x44;
const USER_CONTROL_RELEASED: u8 = 0x45;
const ROUTING_CHANGE: u8 = 0x80;
const ROUTING_INFORMATION: u8 = 0x81;
const ACTIVE_SOURCE: u8 = 0x82;
const REQUEST_ACTIVE_SOURCE: u8 = 0x85;
const SET_STREAM_PATH: u8 = 0x86;
const DEVICE_VENDOR_ID: u8 = 0x87;
const VENDOR_COMMAND: u8 = 0x89;
const GIVE_DEVICE_VENDOR_ID: u8 = 0x8c;
const MENU_REQUEST: u8 = 0x8d;
const MENU_STATUS: u8 = 0x8e;
const GIVE_DEVICE_POWER_STATUS: u8 = 0x8f;
const REPORT_POWER_STATUS: u8 = 0x90;
const VENDOR_COMMAND_WITH_ID: u8 = 0xa0;
const PLAY_FUNCTION: u8 = 0x60;
const STATUS_OK: u8 = 0x01;
const TX_ABORTED: u8 = 0x40;
const RX_TIMEOUT: u8 = 0x02;
const RX_FEATURE_ABORT: u8 = 0x04;
const EVENT_STATE_CHANGE: u32 = 1;
const EVENT_LOST_MESSAGES: u32 = 2;
const EVENT_INITIAL_STATE: u32 = 1;
const EVENT_DROPPED: u32 = 2;
const POWER_ON: u8 = 0;
const POWER_STANDBY: u8 = 1;
const POWER_TO_ON: u8 = 2;
const POWER_TO_STANDBY: u8 = 3;
const POWER_QUERY_FAST: Duration = Duration::from_secs(2);
const POWER_QUERY_INACTIVE: Duration = Duration::from_secs(5);
const POWER_QUERY_ACTIVE: Duration = Duration::from_secs(15);
const STANDBY_DEADLINE: Duration = Duration::from_secs(10);
const WAKE_DEADLINE: Duration = Duration::from_secs(35);
const POWER_TX_DEADLINE: Duration = Duration::from_secs(5);
const WAKE_LINK_SETTLE: Duration = Duration::from_secs(1);
const WAKE_CONFIRM_GRACE: Duration = Duration::from_millis(1500);
const PANASONIC: [u8; 3] = [0x00, 0x80, 0x45];
const PANASONIC_VENDOR: u32 = 0x00_80_45;
const NO_VENDOR: u32 = u32::MAX;

#[repr(C)]
#[derive(Default)]
struct Caps {
    driver: [u8; 32],
    name: [u8; 32],
    available_addresses: u32,
    capabilities: u32,
    version: u32,
}

#[repr(C)]
#[derive(Default)]
struct Addresses {
    logical: [u8; 4],
    mask: u16,
    version: u8,
    count: u8,
    vendor: u32,
    flags: u32,
    name: [u8; 15],
    primary_type: [u8; 4],
    address_type: [u8; 4],
    device_types: [u8; 4],
    features: [[u8; 12]; 4],
}

impl Addresses {
    fn lineup_playback(&self) -> bool {
        self.count == 1
            && self.version == 5
            && matches!(self.vendor, NO_VENDOR | PANASONIC_VENDOR)
            && self.flags & !CONFIG_FAILED == 0
            && self.primary_type[0] == 4
            && self.address_type[0] == 3
            && self.name.starts_with(NAME)
            && self.name[NAME.len()] == 0
    }

    fn playback(vendor: u32) -> Self {
        let mut a = Self {
            count: 1,
            version: 5,
            vendor,
            ..Default::default()
        };
        a.name[..NAME.len()].copy_from_slice(NAME);
        a.primary_type[0] = 4;
        a.address_type[0] = 3;
        a
    }
}

#[repr(C)]
#[derive(Default)]
struct Event {
    ts: u64,
    event: u32,
    flags: u32,
    raw: [u32; 16],
}

impl Event {
    fn physical_change(&self, previous: &mut u16) -> Option<u16> {
        // cec_event_state_change starts with the native-endian physical address.
        // A dropped notification can hide an HPD cycle even when the latest
        // address is unchanged. Otherwise ignore logical-only reclaims.
        let [a, b, ..] = self.raw[0].to_ne_bytes();
        let physical = u16::from_ne_bytes([a, b]);
        if self.flags & EVENT_INITIAL_STATE != 0
            || (*previous == physical && self.flags & EVENT_DROPPED == 0)
        {
            return None;
        }
        *previous = physical;
        Some(physical)
    }
}

#[repr(C)]
#[derive(Debug, Default, PartialEq, Eq)]
struct Message {
    tx_ts: u64,
    rx_ts: u64,
    len: u32,
    timeout: u32,
    sequence: u32,
    flags: u32,
    bytes: [u8; 16],
    reply: u8,
    rx_status: u8,
    tx_status: u8,
    counts: [u8; 4],
}

impl Message {
    fn outgoing(from: u8, to: u8, payload: &[u8]) -> Self {
        let mut msg = Self {
            len: (1 + payload.len()) as u32,
            ..Default::default()
        };
        msg.bytes[0] = (from << 4) | to;
        msg.bytes[1..msg.len as usize].copy_from_slice(payload);
        msg
    }

    fn tv_power(&self, mask: u16) -> Option<u8> {
        let to = self.bytes[0] & 15;
        if self.bytes[0] >> 4 != TV
            || self.rx_status != STATUS_OK
            || !(2..=16).contains(&self.len)
            || (to != BROADCAST && mask & PLAYBACK_MASK & (1 << to) == 0)
        {
            return None;
        }
        match &self.bytes[1..self.len as usize] {
            [STANDBY] => Some(POWER_STANDBY),
            [REPORT_POWER_STATUS, state @ POWER_ON..=POWER_TO_STANDBY] => Some(*state),
            // These exact VIERA notifications don't establish vendor identity;
            // only Device Vendor ID from logical address 0 does.
            [
                VENDOR_COMMAND_WITH_ID,
                0x00,
                0x80,
                0x45,
                0x20,
                state @ 0..=1,
            ] if to == BROADCAST => Some(*state),
            [VENDOR_COMMAND_WITH_ID, 0x00, 0x80, 0x45, 0x06, 0x05] => Some(POWER_ON),
            _ => None,
        }
    }
}

fn is_standby(state: u8) -> bool {
    matches!(state, POWER_STANDBY | POWER_TO_STANDBY)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Source {
    physical: u16,
    logical: u8,
}

impl Source {
    fn registered(physical: u16, mask: u16) -> Option<Self> {
        (physical != 0
            && valid_physical(physical)
            && mask.count_ones() == 1
            && mask & PLAYBACK_MASK != 0)
            .then(|| Self {
                physical,
                logical: mask.trailing_zeros() as u8,
            })
    }

    fn announce(self) -> Message {
        let [hi, lo] = self.physical.to_be_bytes();
        Message::outgoing(self.logical, BROADCAST, &[ACTIVE_SOURCE, hi, lo])
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b] = self.physical.to_be_bytes();
        write!(
            f,
            "{:x}.{:x}.{:x}.{:x} (logical {})",
            a >> 4,
            a & 15,
            b >> 4,
            b & 15,
            self.logical
        )
    }
}

// 0.0.0.0 is a valid route on the bus (the TV itself), not a source address.
fn valid_physical(address: u16) -> bool {
    address != INVALID_PHYSICAL
        && (0..4)
            .map(|n| (address >> (4 * n)) & 15)
            .skip_while(|&n| n == 0)
            .all(|n| n != 0)
}

fn below_route(address: u16, parent: u16) -> bool {
    parent != 0 && {
        let shift = parent.trailing_zeros() / 4 * 4;
        (address >> shift) == (parent >> shift)
    }
}

#[derive(Default)]
struct Routing {
    source: Option<Source>,
    physical: Option<u16>,
    active: bool,
    menu: bool,
    auto_pending: bool,
    awaiting_switch: Option<u16>,
    tv_power: Option<u8>,
    // TVs can drop HPD on input changes. Do not undo an observed selection
    // of another source just because the same physical address reappears.
    displaced: Option<u16>,
}

impl Routing {
    fn update(&mut self, source: Option<Source>) -> bool {
        if self.source == source {
            return false;
        }
        self.source = source;
        if let Some(source) = source {
            self.physical = Some(source.physical);
        }
        self.stop();
        self.tv_power = None;
        self.auto_pending = source.is_some_and(|source| {
            if self.displaced == Some(source.physical) {
                false
            } else {
                self.displaced = None;
                true
            }
        });
        true
    }

    fn set_physical(&mut self, physical: Option<u16>) {
        self.physical = physical;
        self.stop();
        self.tv_power = None;
    }

    fn stop(&mut self) {
        self.active = false;
        self.menu = false;
        self.awaiting_switch = None;
    }

    fn observe_power(&mut self, state: u8, new_standby: bool) -> bool {
        if new_standby {
            self.stop();
            self.auto_pending = false;
        }
        self.tv_power.replace(state) != Some(state)
    }

    fn displaced(&mut self) {
        self.displaced = self.physical;
        self.auto_pending = false;
        self.stop();
    }

    fn activate(&mut self) -> bool {
        let enable_menu = !self.active;
        self.menu |= enable_menu;
        self.active = true;
        self.auto_pending = false;
        self.awaiting_switch = None;
        self.displaced = None;
        enable_menu
    }

    fn announce(&mut self, reason: &'static str) -> Announcement {
        Announcement {
            reason,
            enable_menu: self.activate(),
        }
    }

    fn automatic(&mut self) -> Option<Announcement> {
        (self.auto_pending && self.tv_power == Some(POWER_ON))
            .then(|| self.announce("TV reports on"))
    }

    fn select(&mut self, address: u16, reason: &'static str) -> Option<Action> {
        let physical = self.physical?;
        if !valid_physical(address) {
            return None;
        }
        if address == physical {
            self.awaiting_switch = None;
            self.auto_pending = false;
            return Some(Action::Selected(reason));
        }
        self.displaced();
        // An AVR's parent route is not an explicit selection of this player.
        if below_route(physical, address) {
            self.awaiting_switch = Some(address);
        }
        Some(Action::Displaced)
    }

    fn broadcast(&mut self, from: u8, payload: &[u8]) -> Option<Action> {
        match (from, payload) {
            (TV, [SET_STREAM_PATH, hi, lo]) => {
                self.select(u16::from_be_bytes([*hi, *lo]), "TV Set Stream Path")
            }
            (TV, [ROUTING_CHANGE, _, _, hi, lo]) => {
                self.select(u16::from_be_bytes([*hi, *lo]), "TV Routing Change")
            }
            (_, [ROUTING_INFORMATION, hi, lo]) => {
                let address = u16::from_be_bytes([*hi, *lo]);
                if from == TV
                    || self
                        .awaiting_switch
                        .is_some_and(|parent| below_route(address, parent))
                {
                    self.select(address, "Routing Information selects LineUp")
                } else {
                    None
                }
            }
            (_, [REQUEST_ACTIVE_SOURCE]) if self.active => Some(Action::Announce(Announcement {
                reason: "Request Active Source",
                enable_menu: false,
            })),
            (_, [ACTIVE_SOURCE, hi, lo]) if valid_physical(u16::from_be_bytes([*hi, *lo])) => {
                self.displaced();
                Some(Action::Displaced)
            }
            (TV, [DEVICE_VENDOR_ID, a, b, c]) => Some(Action::TvVendor([*a, *b, *c])),
            _ => None,
        }
    }

    fn directed(&mut self, from: u8, to: u8, payload: &[u8]) -> Option<Action> {
        let response = |payload: &[u8]| Some(Action::Reply(Message::outgoing(to, from, payload)));
        match payload {
            // Linux handles name, vendor, physical address and version in follower mode;
            // it leaves power and the CEC 1.4 Device Menu Control exchange to us.
            [GIVE_DEVICE_POWER_STATUS] => response(&[REPORT_POWER_STATUS, POWER_ON]),
            [FEATURE_ABORT, opcode, reason] if from == TV => {
                Some(Action::TvAbort(*opcode, *reason))
            }
            [MENU_REQUEST, mode @ 0..=2] => {
                if *mode != 2 {
                    self.menu = *mode == 0;
                }
                response(&[MENU_STATUS, u8::from(!self.menu)])
            }
            [MENU_REQUEST, _] => response(&[FEATURE_ABORT, MENU_REQUEST, 3]), // Invalid Operand
            // We have no subscription to the player's playback state: don't
            // advertise deck status or report a fabricated transport position.
            [GIVE_DECK_STATUS, _] => response(&[FEATURE_ABORT, GIVE_DECK_STATUS, 0]),
            // libCEC recognizes this request by its length and first two
            // operands. Keep the final byte opaque and accept observed variants.
            [VENDOR_COMMAND, 0x10, 0x01, 0x03..=0x05] if from == TV => {
                Some(Action::VieraCapabilitiesRequested)
            }
            _ => None,
        }
    }
}

#[derive(Copy, Clone)]
struct Press {
    command: (u8, Option<u8>),
    first: u64,
    last: u64,
    emitted: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Announcement {
    reason: &'static str,
    enable_menu: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Key(&'static str),
    Selected(&'static str),
    Displaced,
    Announce(Announcement),
    Reply(Message),
    TvPower(u8),
    TvAbort(u8, u8),
    TvVendor([u8; 3]),
    VieraCapabilitiesRequested,
}

#[derive(Default)]
struct Remote {
    held: [Option<Press>; 15],
    routing: Routing,
}

impl Remote {
    fn event(&mut self, msg: &Message, mask: u16) -> Option<Action> {
        // Nonblocking CEC_TRANSMIT completions also arrive via CEC_RECEIVE.
        if msg.sequence != 0 || msg.rx_status != STATUS_OK || !(2..=16).contains(&msg.len) {
            return None;
        }
        let (from, to) = (msg.bytes[0] >> 4, msg.bytes[0] & 15);
        let playback = mask & PLAYBACK_MASK;
        if mask & (1 << from) != 0 {
            return None;
        }
        // Broadcast power is TV-wide, even while our logical address is being reclaimed.
        if from == TV
            && let Some(state) = msg.tv_power(playback)
        {
            return Some(Action::TvPower(state));
        }
        let payload = &msg.bytes[1..msg.len as usize];
        if to == BROADCAST {
            // Unregistered HDMI switches can relay routing information.
            if from != BROADCAST || payload[0] == ROUTING_INFORMATION {
                return self.routing.broadcast(from, payload);
            }
            return None;
        }
        if from == BROADCAST || playback & (1 << to) == 0 {
            return None;
        }

        let held = &mut self.held[from as usize];
        match payload {
            // Deck commands are standalone requests, not presses awaiting a release.
            [PLAY, mode] => play_mode(*mode).map(Action::Key),
            [DECK_CONTROL, mode] => Some(Action::Key(match mode {
                1 => "next",     // Skip Forward
                2 => "previous", // Skip Reverse
                3 => "stop",
                _ => return None,
            })),
            [USER_CONTROL_RELEASED] => {
                *held = None;
                None
            }
            [USER_CONTROL_PRESSED, code, operands @ ..] => {
                let (mode, key) = match (*code, operands) {
                    (PLAY_FUNCTION, [mode]) => {
                        (Some(*mode), play_mode(*mode).map(|key| (key, false)))
                    }
                    (_, []) => (None, key(*code)),
                    // Other standard UCP commands with operands are not mapped,
                    // but a different command still ends the previous press.
                    (0x56 | 0x57 | 0x68..=0x6a, [_]) | (0x67, [_, _, _, _]) => (None, None),
                    _ => return None,
                };
                let Some((key, repeatable)) = key else {
                    *held = None;
                    return None;
                };
                let command = (*code, mode);
                let at = msg.rx_ts;
                if let Some(press) = held
                    && press.command == command
                    && at.saturating_sub(press.last) < HOLD_TIMEOUT_NS
                {
                    press.last = at;
                    // Let held arrows traverse the OSD sooner, without making
                    // a short volume/seek press accidentally fire twice.
                    let delay = if matches!(key, "up" | "down" | "left" | "right") {
                        240_000_000
                    } else {
                        350_000_000
                    };
                    if repeatable
                        && at.saturating_sub(press.first) >= delay
                        && at.saturating_sub(press.emitted) >= 120_000_000
                    {
                        press.emitted = at;
                        return Some(Action::Key(key));
                    }
                    return None;
                }
                *held = Some(Press {
                    command,
                    first: at,
                    last: at,
                    emitted: at,
                });
                Some(Action::Key(key))
            }
            _ => self.routing.directed(from, to, payload),
        }
    }
}

fn play_mode(mode: u8) -> Option<&'static str> {
    Some(match mode {
        0x24 => "play",  // Play Forward
        0x25 => "pause", // Play Still
        0x05..=0x07 => "fast_forward",
        0x09..=0x0b => "rewind",
        _ => return None,
    })
}

fn key(code: u8) -> Option<(&'static str, bool)> {
    Some(match code {
        0x00 | 0x2b => ("ok", false),
        0x01 => ("up", true),
        0x02 => ("down", true),
        0x03 => ("left", true),
        0x04 => ("right", true),
        0x09..=0x0c | 0x10 | 0x11 => ("menu", false),
        0x0d => ("back", false),
        0x30 => ("channel_up", false),
        0x31 => ("channel_down", false),
        0x41 => ("volume_up", true),
        0x42 => ("volume_down", true),
        0x43 => ("mute", false),
        0x44 | PLAY_FUNCTION => ("play", false),
        0x45 | 0x64 => ("stop", false),
        0x46 | 0x61 => ("pause", false), // Pause and deterministic Pause-Play Function.
        0x48 => ("rewind", true),
        0x49 => ("fast_forward", true),
        0x4b => ("next", false),
        0x4c => ("previous", false),
        _ => return None,
    })
}

fn caps(fd: &File) -> io::Result<Caps> {
    let mut caps = Caps::default();
    ioctl(fd, READ | WRITE, b'a', 0, &mut caps)?;
    Ok(caps)
}

fn addresses(fd: &File) -> io::Result<Addresses> {
    let mut a = Addresses::default();
    ioctl(fd, READ, b'a', 3, &mut a)?;
    Ok(a)
}

fn physical(fd: &File) -> io::Result<u16> {
    let mut addr = INVALID_PHYSICAL;
    ioctl(fd, READ, b'a', 1, &mut addr)?;
    Ok(addr)
}

// An HDMI VSDB in the CTA extension supplies the CEC address for this
// particular HDMI chain. Never guess a fixed address or reuse another output's.
fn edid_address(edid: &[u8]) -> Option<u16> {
    let base = edid.get(..128)?;
    if !base.starts_with(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]) {
        return None;
    }
    let valid = |block: &[u8]| block.iter().copied().fold(0u8, u8::wrapping_add) == 0;
    if !valid(base) {
        return None;
    }
    for block in edid[128..].chunks_exact(128).take(base[126] as usize) {
        if block[0] != 2 || !valid(block) || !(4..=127).contains(&block[2]) {
            continue;
        }
        let mut data = &block[4..block[2] as usize];
        while let Some((&header, payload)) = data.split_first() {
            let len = (header & 31) as usize;
            let Some(v) = payload.get(..len) else { break };
            if header >> 5 == 3 && v.len() >= 5 && v.starts_with(&[0x03, 0x0c, 0x00]) {
                let address = u16::from_be_bytes([v[3], v[4]]);
                if address != 0 && valid_physical(address) {
                    return Some(address);
                }
            }
            data = &payload[len..];
        }
    }
    None
}

fn single_hdmi_address() -> Option<u16> {
    let mut connected = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            path.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.contains("-HDMI-"))
                && super::linux::text(path.join("status")).as_deref() == Some("connected")
        });
    let first = connected.next()?;
    if connected.next().is_some() {
        return None;
    }
    edid_address(&std::fs::read(first.join("edid")).ok()?)
}

// Keep the device number in addition to the driver/name: identical CEC
// adapters on different buses must not share a pending wake.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AdapterId {
    device: u64,
    driver: [u8; 32],
    name: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Route(&'static str),
    Remote,
}

struct PendingWake {
    id: AdapterId,
    standby_route: Option<u16>,
    on: bool,
    saw_on: bool,
    wait_reported: bool,
    selection: Option<Selection>,
    switch_available: bool,
}

struct PowerEvents {
    tx: Sender<String>,
    control: Option<AdapterId>,
    on_reported: bool,
    wake: Option<PendingWake>,
    saw_standby: bool,
    pending: VecDeque<&'static str>,
}

impl PowerEvents {
    fn new(tx: Sender<String>) -> Self {
        Self {
            tx,
            control: None,
            on_reported: false,
            wake: None,
            saw_standby: false,
            pending: VecDeque::new(),
        }
    }

    fn set_control(&mut self, control: Option<AdapterId>) {
        if self.control == control {
            return;
        }
        if self.control.is_some() {
            self.send("tv_unavailable");
        }
        self.control = control;
        self.on_reported = false;
        if control.is_some() {
            self.send("tv_ready");
        }
    }

    fn confirm_on(&mut self, id: AdapterId) {
        if self.control == Some(id) && !self.on_reported && !self.waiting(id) {
            self.on_reported = true;
            self.send("tv_on");
        }
    }

    fn begin_wake(&mut self, id: AdapterId, physical: u16) -> bool {
        if self.waiting(id) {
            return false;
        }
        self.wake = Some(PendingWake {
            id,
            standby_route: Some(physical),
            on: false,
            saw_on: false,
            wait_reported: false,
            selection: None,
            switch_available: false,
        });
        true
    }

    fn waiting(&self, id: AdapterId) -> bool {
        self.wake.as_ref().is_some_and(|wake| wake.id == id)
    }

    // Returns a new standby edge, not successive reports of the same standby.
    fn observe(&mut self, id: AdapterId, physical: Option<u16>, state: u8) -> bool {
        if self.control.is_some_and(|control| control != id)
            || self.wake.as_ref().is_some_and(|wake| wake.id != id)
        {
            return false;
        }
        if is_standby(state) {
            if self.wake.as_ref().is_some_and(|wake| !wake.saw_on) {
                return false;
            }
            self.wake = Some(PendingWake {
                id,
                standby_route: physical,
                on: false,
                saw_on: false,
                wait_reported: false,
                selection: None,
                switch_available: true,
            });
            self.saw_standby = true;
            self.on_reported = false;
            self.send("tv_standby");
            return true;
        }
        if let Some(wake) = &mut self.wake {
            wake.on = state == POWER_ON;
            wake.saw_on |= wake.on;
        } else if state == POWER_ON {
            self.confirm_on(id);
        }
        false
    }

    fn select(&mut self, id: AdapterId, selection: Selection) {
        if let Some(wake) = self.wake.as_mut().filter(|wake| wake.id == id) {
            // Retain a TV routing request if it was followed by a key.
            if wake.selection.is_none() || matches!(selection, Selection::Route(_)) {
                wake.selection = Some(selection);
            }
        }
    }

    fn targeted_key(&mut self, id: AdapterId, msg: &Message, key: &'static str) -> bool {
        // Called only for a decoded key already addressed to our playback LA.
        // System volume keys are not evidence of the selected video input.
        if !self.waiting(id)
            || msg.bytes[0] >> 4 != TV
            || matches!(key, "volume_up" | "volume_down" | "mute")
        {
            return false;
        }
        self.select(id, Selection::Remote);
        // Deliver an explicit manual command before its resulting tv_on:
        // the user may have remapped it to pause or toggle.
        self.send(key);
        true
    }

    fn displace(&mut self, id: AdapterId) {
        if let Some(wake) = self.wake.as_mut().filter(|wake| wake.id == id) {
            wake.selection = None;
            // A TV can boot onto its default input. Once awake, honor later
            // route changes instead of trying to override the user's choice.
            wake.switch_available &= !wake.saw_on;
        }
    }

    fn invalidate(&mut self, id: AdapterId) {
        if let Some(wake) = self.wake.as_mut().filter(|wake| wake.id == id) {
            wake.on = false;
            wake.selection = None;
            // HPD may have dropped because the awake TV chose another input.
            wake.switch_available &= !wake.saw_on;
        }
    }

    // Decide after reading queued frames: another source may have displaced
    // an earlier route selection or already answered the user's input choice.
    fn finish(&mut self, id: AdapterId, registered: bool) -> Option<Selection> {
        let wake = self.wake.as_mut().filter(|wake| wake.id == id && wake.on)?;
        if let Some(selection) = wake.selection {
            if registered {
                self.finish_on(id);
                return Some(selection);
            }
        } else if !wake.wait_reported {
            wake.wait_reported = true;
            self.send("tv_wait_input");
        }
        None
    }

    fn finish_inferred_wake(&mut self, id: AdapterId) -> bool {
        if self
            .wake
            .as_ref()
            .is_some_and(|wake| wake.id == id && wake.on)
        {
            self.finish_on(id);
            true
        } else {
            false
        }
    }

    fn finish_on(&mut self, id: AdapterId) {
        self.wake = None;
        self.on_reported = self.control == Some(id);
        self.send("tv_on");
    }

    fn input_request(
        &mut self,
        id: AdapterId,
        source: Source,
        resume_requested: bool,
    ) -> Option<Message> {
        let wake = self.wake.as_mut().filter(|wake| {
            resume_requested
                && wake.id == id
                && wake.on
                && wake.switch_available
                && wake.selection.is_none()
                && wake.standby_route == Some(source.physical)
        })?;
        wake.switch_available = false;
        Some(source.announce())
    }

    fn wake_failed(&mut self, id: AdapterId, created_wake: bool) {
        if created_wake
            && self
                .wake
                .as_ref()
                .is_some_and(|wake| wake.id == id && !wake.saw_on)
        {
            self.wake = None;
        }
    }

    fn hotplug(&mut self) {
        // A pending resample will see the latest display state.
        if !self.pending.contains(&"tv_hotplug") {
            self.send("tv_hotplug");
        }
    }

    fn send(&mut self, event: &'static str) {
        self.flush();
        if self.pending.is_empty()
            && let Ok(permit) = self.tx.try_reserve()
        {
            permit.send(event.into());
        } else if !self.tx.is_closed() {
            self.pending.push_back(event);
        }
    }

    fn send_key(&mut self, id: AdapterId, msg: &Message, key: &'static str) -> bool {
        if self.targeted_key(id, msg, key) {
            return true;
        }
        // Ordinary keys are best effort; never jump ahead of queued TV events.
        self.flush();
        if self.pending.is_empty()
            && let Ok(permit) = self.tx.try_reserve()
        {
            permit.send(key.into());
            return true;
        }
        false
    }

    fn flush(&mut self) {
        while let Some(&event) = self.pending.front() {
            let Ok(permit) = self.tx.try_reserve() else {
                break;
            };
            permit.send(event.into());
            self.pending.pop_front();
        }
    }
}

enum PowerReply {
    WaitingOrSuperseded,
    Status(u8),
    Failed,
}

struct PendingPowerQuery {
    sequence: u32,
    superseded: bool,
}

#[derive(Default)]
struct PowerQuery {
    pending: Option<PendingPowerQuery>,
    next: Option<Instant>,
    failures: u8,
}

impl PowerQuery {
    fn due(&self, now: Instant) -> bool {
        self.pending.is_none() && self.next.is_none_or(|next| now >= next)
    }

    fn started(&mut self, sequence: u32) {
        self.pending = Some(PendingPowerQuery {
            sequence,
            superseded: false,
        });
    }

    fn reply(&mut self, msg: &Message, mask: u16) -> Option<PowerReply> {
        let pending = self.pending.as_ref()?;
        if pending.sequence != msg.sequence {
            return None;
        }
        if msg.rx_status == 0 && msg.tx_status & STATUS_OK != 0 {
            return Some(PowerReply::WaitingOrSuperseded); // A bus ACK isn't a power report.
        }
        let superseded = pending.superseded;
        self.pending = None;
        if superseded {
            return Some(PowerReply::WaitingOrSuperseded);
        }
        if msg.bytes[1] == REPORT_POWER_STATUS
            && let Some(state) = msg.tv_power(mask)
        {
            Some(PowerReply::Status(state))
        } else {
            Some(PowerReply::Failed)
        }
    }

    fn observe(&mut self, now: Instant, state: u8, active: bool) {
        if let Some(pending) = &mut self.pending {
            pending.superseded = true;
        }
        self.failures = 0;
        let interval = match (state, active) {
            (POWER_ON, true) => POWER_QUERY_ACTIVE,
            (POWER_ON, false) => POWER_QUERY_INACTIVE,
            _ => POWER_QUERY_FAST,
        };
        self.next = Some(now + interval);
    }

    fn inactive(&mut self, now: Instant) {
        self.limit_wait(now + POWER_QUERY_INACTIVE);
    }

    fn limit_wait(&mut self, sooner: Instant) {
        if let Some(next) = &mut self.next {
            *next = (*next).min(sooner);
        }
    }

    fn failed(&mut self, now: Instant, waking: bool) -> bool {
        let first = self.failures == 0;
        // A sleeping TV may not answer until it wakes. Check it sooner than
        // an unknown/unresponsive TV while keeping traffic bounded in both cases.
        let shift = self.failures.min(if waking { 1 } else { 3 });
        self.next = Some(now + POWER_QUERY_FAST * (1 << shift));
        self.failures = (self.failures + 1).min(3);
        first
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerTarget {
    Standby,
    Wake,
}

impl PowerTarget {
    fn message(self, source: Option<Source>) -> Option<Message> {
        let from = match self {
            Self::Standby => source?.logical,
            // Linux permits this directed message from the Unregistered LA
            // without a physical address on adapters that can send without HPD.
            Self::Wake => source.map_or(BROADCAST, |source| source.logical),
        };
        Some(Message::outgoing(from, TV, &[self.opcode()]))
    }

    fn opcode(self) -> u8 {
        match self {
            Self::Standby => STANDBY,
            Self::Wake => IMAGE_VIEW_ON,
        }
    }
}

#[derive(Clone, Copy)]
enum PowerStage {
    Sending {
        sequence: u32,
        by: Instant,
        can_retry: bool,
    },
    RetryWake,
    Accepted,
    Announcing {
        sequence: u32,
        by: Instant,
    },
    Announced {
        verify_at: Instant,
        min_report_ts: u64,
        confirmed: bool,
    },
    Failed,
}

struct PowerCommand {
    target: PowerTarget,
    route: u16,
    deadline: Instant,
    stage: PowerStage,
    tx_ts: Option<u64>,
    registration: Option<(Source, Instant)>,
    created_wake: bool,
    // A competing input change after On is not a request to steal it back.
    displaced: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PowerSample {
    Observe,
    Ignore,
    StandbyConfirmed,
    WakeInterrupted,
}

impl PowerCommand {
    fn sample(&self, state: u8, msg: &Message, saw_on: bool) -> PowerSample {
        let remote_standby = msg.sequence == 0 && msg.bytes[1] == STANDBY;
        let fresh = self.tx_ts.is_some_and(|ts| msg.rx_ts >= ts);
        match self.target {
            PowerTarget::Standby if is_standby(state) && (fresh || remote_standby) => {
                PowerSample::StandbyConfirmed
            }
            PowerTarget::Wake if remote_standby || (fresh && saw_on && is_standby(state)) => {
                PowerSample::WakeInterrupted
            }
            PowerTarget::Wake if fresh && !is_standby(state) => PowerSample::Observe,
            _ => PowerSample::Ignore,
        }
    }

    fn complete(&mut self, msg: &Message, now: Instant) -> bool {
        if msg.tx_status == 0 {
            return false;
        }
        let ok = msg.tx_status & STATUS_OK != 0;
        self.stage = match self.stage {
            PowerStage::Sending {
                sequence,
                can_retry,
                ..
            } if sequence == msg.sequence => {
                if ok {
                    self.tx_ts = Some(msg.tx_ts);
                    PowerStage::Accepted
                } else if self.target == PowerTarget::Wake
                    && can_retry
                    && msg.tx_status & TX_ABORTED != 0
                {
                    PowerStage::RetryWake
                } else {
                    PowerStage::Failed
                }
            }
            PowerStage::Announcing { sequence, .. } if sequence == msg.sequence => {
                if ok {
                    PowerStage::Announced {
                        verify_at: now + WAKE_CONFIRM_GRACE,
                        min_report_ts: msg
                            .tx_ts
                            .saturating_add(WAKE_CONFIRM_GRACE.as_nanos() as u64),
                        confirmed: false,
                    }
                } else {
                    PowerStage::Failed
                }
            }
            _ => return false,
        };
        true
    }

    fn tx_pending(&self) -> bool {
        matches!(
            self.stage,
            PowerStage::Sending { .. } | PowerStage::Announcing { .. }
        )
    }

    fn set_registration(&mut self, source: Option<Source>, now: Instant) -> bool {
        if self.target != PowerTarget::Wake || self.registration.map(|(source, _)| source) == source
        {
            return false;
        }
        self.registration = source.map(|source| (source, now));
        self.invalidate_announcement();
        true
    }

    fn invalidate_announcement(&mut self) {
        if matches!(
            self.stage,
            PowerStage::Announcing { .. } | PowerStage::Announced { .. }
        ) {
            self.stage = PowerStage::Accepted;
        }
    }

    fn request_input(&self, now: Instant, awake: bool) -> bool {
        !self.displaced
            && awake
            && matches!(self.stage, PowerStage::Accepted)
            && self
                .registration
                .is_some_and(|(_, since)| now >= since + WAKE_LINK_SETTLE)
    }

    fn verify_at(&self) -> Option<Instant> {
        match self.stage {
            PowerStage::Announced { verify_at, .. } => Some(verify_at),
            _ => None,
        }
    }

    fn observe_wake_status(&mut self, state: u8, msg: &Message) {
        if state == POWER_TO_ON {
            self.invalidate_announcement();
        } else if let PowerStage::Announced { min_report_ts, confirmed, .. } = &mut self.stage
            // Only a fresh standard reply to our post-announcement power query
            // corroborates the fallback. Vendor traffic isn't input evidence.
            && msg.sequence != 0
            && msg.bytes[1..3] == [REPORT_POWER_STATUS, POWER_ON]
            && msg.rx_ts >= *min_report_ts
        {
            *confirmed = true;
        }
    }

    fn input_inferred(&self) -> bool {
        !self.displaced
            && self.registration.is_some()
            && matches!(
                self.stage,
                PowerStage::Announced {
                    confirmed: true,
                    ..
                }
            )
    }

    fn timed_out(&self, now: Instant) -> bool {
        now >= self.deadline
            || matches!(self.stage,
                PowerStage::Sending { by, .. } | PowerStage::Announcing { by, .. } if now >= by)
    }
}

#[derive(Default)]
struct ClaimRetry {
    next: Option<Instant>,
    failures: u8,
}

impl ClaimRetry {
    fn due(&self, now: Instant) -> bool {
        self.next.is_some_and(|at| now >= at)
    }

    // Only called for an empty adapter or our own playback configuration.
    fn should_claim(&mut self, a: &Addresses, connected: bool, now: Instant) -> bool {
        // Clearing the addresses on shutdown leaves CONFIG_FAILED set on Linux.
        // With no configuration there is nothing for the kernel to retry.
        if a.count == 0 || !connected || a.mask != 0 {
            *self = Self::default();
            return a.count == 0;
        }
        if a.flags & CONFIG_FAILED == 0 {
            self.next = None; // Kernel claim in progress; wait for its state event.
            return false;
        }
        if self.due(now) {
            self.next = None;
            return true;
        }
        if self.next.is_none() {
            self.next = Some(now + Duration::from_secs(2 << self.failures));
            self.failures = (self.failures + 1).min(5);
        }
        false
    }
}

#[derive(Default, PartialEq, Eq)]
enum VieraRequest {
    #[default]
    Idle,
    Pending,
    Answered,
}

// A TV can drop HPD before userspace reads its Standby frame. Preserve
// only standby evidence from the original route immediately before a known
// disconnect; never reuse old-route wake, key or selection messages.
struct StandbyWindow {
    physical: Option<u16>,
    mask: u16,
    after: u64,
    through: u64,
}

impl StandbyWindow {
    fn state(&self, msg: &Message) -> Option<u8> {
        if msg.rx_ts <= self.after || msg.rx_ts > self.through {
            return None;
        }
        msg.tv_power(self.mask).filter(|state| is_standby(*state))
    }
}

#[derive(Default)]
struct AdapterEvents {
    refresh: bool,
    hotplug: bool,
    disconnected: bool,
    standby: Option<StandbyWindow>,
}

struct Adapter {
    path: PathBuf,
    id: AdapterId,
    fd: File,
    mask: u16,
    last_physical: u16,
    route_changed_at: u64,
    configurable: bool,
    owns_addresses: bool,
    claim_retry: ClaimRetry,
    userspace_physical: bool,
    owned_physical: Option<u16>,
    remote: Remote,
    vendor_probe_started: bool,
    power_query: PowerQuery,
    power_command: Option<PowerCommand>,
    last_registered_route: Option<u16>,
    link_lost_at: Option<u64>,
    vendor_probe: Option<u32>,
    tv_vendor: Option<[u8; 3]>,
    registered_vendor: u32,
    viera_request: VieraRequest,
    deferred_announce: Option<Announcement>,
    menu_after: Option<u32>,
    saw_key: bool,
    saw_unmapped_key: bool,
}

impl Adapter {
    fn open(path: &Path) -> io::Result<Self> {
        let fd = open_node(path)?;
        let caps = caps(&fd)?;
        let configurable = caps.capabilities & LOG_ADDRS != 0 && caps.available_addresses > 0;
        if caps.capabilities & TRANSMIT == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        ioctl(&fd, WRITE, b'a', 9, &mut { FOLLOWER })?;
        let mut adapter = Self {
            path: path.into(),
            id: AdapterId {
                device: fd.metadata()?.rdev(),
                driver: caps.driver,
                name: caps.name,
            },
            fd,
            mask: 0,
            last_physical: INVALID_PHYSICAL,
            route_changed_at: 0,
            configurable,
            owns_addresses: false,
            claim_retry: ClaimRetry::default(),
            userspace_physical: caps.capabilities & PHYS_ADDR != 0,
            owned_physical: None,
            remote: Remote::default(),
            vendor_probe_started: false,
            power_query: PowerQuery::default(),
            power_command: None,
            last_registered_route: None,
            link_lost_at: None,
            vendor_probe: None,
            tv_vendor: None,
            registered_vendor: NO_VENDOR,
            viera_request: VieraRequest::Idle,
            deferred_announce: None,
            menu_after: None,
            saw_key: false,
            saw_unmapped_key: false,
        };
        adapter.last_physical = adapter.refresh()?;
        Ok(adapter)
    }

    fn desired_vendor(&self) -> u32 {
        if self.tv_vendor == Some(PANASONIC)
            && (self.registered_vendor == PANASONIC_VENDOR
                || (self.power_query.pending.is_none()
                    && !self
                        .power_command
                        .as_ref()
                        .is_some_and(PowerCommand::tx_pending)))
        {
            PANASONIC_VENDOR
        } else {
            NO_VENDOR
        }
    }

    fn refresh(&mut self) -> io::Result<u16> {
        let physical = physical(&self.fd)?;
        let route = (physical != 0 && valid_physical(physical)).then_some(physical);
        if self.remote.routing.physical != route {
            self.update_source(None);
            self.remote.routing.set_physical(route);
        }
        let mut a = addresses(&self.fd)?;
        if a.count != 0 && !a.lineup_playback() {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }

        let vendor = self.desired_vendor();
        let change_identity = self.configurable && a.count != 0 && a.vendor != vendor;
        if change_identity {
            self.clear_power_registration();
            // Linux's core answers Give Device Vendor ID using the identity
            // stored at claim time. Updating it requires clearing and claiming
            // our own playback address again; no follower passthrough needed.
            self.mask = 0;
            a = Addresses::default();
            match ioctl(&self.fd, READ | WRITE, b'a', 4, &mut a) {
                Ok(()) => {
                    // The ioctl copies the old flags back, including CONFIG_FAILED.
                    a = Addresses::default();
                }
                Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
                    // A concurrent HDMI state change started a kernel claim.
                    // Retry at the next state event, once that claim finishes.
                    return Ok(physical);
                }
                Err(err) => return Err(err),
            }
            self.vendor_probe = None;
            self.menu_after = None;
            if self.remote.routing.active {
                self.deferred_announce.get_or_insert(Announcement {
                    reason: "playback identity changed",
                    enable_menu: self.remote.routing.menu,
                });
            }
        }
        if !self.configurable && a.count == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        let now = Instant::now();
        let pending = self.claim_retry.next;
        if self.configurable && self.claim_retry.should_claim(&a, route.is_some(), now) {
            // Linux accepts a fresh request after an unsuccessful poll, but
            // rejects one while it is still claiming or already configured.
            a = Addresses::playback(vendor);
            ioctl(&self.fd, READ | WRITE, b'a', 4, &mut a)?;
            self.owns_addresses = true;
            if change_identity && vendor == PANASONIC_VENDOR {
                self.log(format_args!(
                    "reclaiming playback with Panasonic vendor ID for confirmed VIERA TV"
                ));
            }
        }
        self.registered_vendor = a.vendor;
        let source = Source::registered(physical, a.mask);
        if let Some(source) = source {
            self.last_registered_route = Some(source.physical);
        }
        self.mask = if source.is_some() { a.mask } else { 0 };
        if vendor == PANASONIC_VENDOR && self.remote.routing.source.is_some() {
            // Keep the verified TV and its routing decision through our own
            // temporary loss of the logical address, but use the new LA if it changed.
            if let Some(source) = source
                && self.remote.routing.source.replace(source) != Some(source)
            {
                self.remote.held.fill(None);
                self.log(format_args!("CEC playback route {source} registered"));
            }
        } else {
            self.update_source(source);
        }
        if let Some(next) = self.claim_retry.next {
            if pending.is_none() {
                self.log(format_args!(
                    "could not claim a playback logical address at {physical:#06x}; retrying in {}s",
                    next.duration_since(now).as_secs()
                ));
            }
        } else if physical == INVALID_PHYSICAL && !self.vendor_probe_started {
            self.log(format_args!(
                "waiting for the HDMI physical address (check HDMI hotplug and EDID)"
            ));
        } else if a.mask != 0 && self.remote.routing.source.is_none() {
            self.log(format_args!(
                "unusable playback route: physical {physical:#06x}, logical mask {:#06x}",
                a.mask
            ));
        }
        Ok(physical)
    }

    fn update_source(&mut self, source: Option<Source>) {
        let previous = self.remote.routing.source;
        if self.remote.routing.update(source) {
            self.remote.held.fill(None);
            self.vendor_probe_started = false;
            self.power_query = PowerQuery::default();
            self.vendor_probe = None;
            self.tv_vendor = None;
            self.viera_request = VieraRequest::Idle;
            self.deferred_announce = None;
            self.menu_after = None;
            self.saw_key = false;
            self.saw_unmapped_key = false;
            if let Some(source) = source {
                self.log(format_args!("CEC playback route {source} registered"));
            } else if let Some(previous) = previous {
                self.log(format_args!("lost CEC playback route {previous}"));
            }
        }
    }

    fn update_physical(&mut self, hdmi: Option<u16>) -> io::Result<()> {
        // Drivers such as vc4_hdmi supply the physical address from DRM.
        // On adapters that leave it to userspace, EDID is only safe to use when
        // exactly one connector can be associated with the CEC adapter.
        let current = physical(&self.fd)?;
        if current == INVALID_PHYSICAL || Some(current) == self.owned_physical {
            let mut desired = hdmi.unwrap_or(INVALID_PHYSICAL);
            if current != desired {
                ioctl(&self.fd, WRITE, b'a', 2, &mut desired)?;
                self.owned_physical = hdmi;
            }
        }
        Ok(())
    }

    fn release(&mut self) -> io::Result<()> {
        if self.owns_addresses || self.owned_physical.is_some() {
            let current = addresses(&self.fd)?;
            if current.count == 0 || current.lineup_playback() {
                let physical_reset = if self.owned_physical.is_some()
                    && physical(&self.fd).ok() == self.owned_physical
                {
                    let result = ioctl(&self.fd, WRITE, b'a', 2, &mut { INVALID_PHYSICAL });
                    if result.is_ok() {
                        self.owned_physical = None;
                    }
                    result
                } else {
                    Ok(())
                };
                if self.owns_addresses && current.count != 0 {
                    ioctl(&self.fd, READ | WRITE, b'a', 4, &mut Addresses::default())?;
                }
                physical_reset?;
            }
            self.owns_addresses = false;
        }
        Ok(())
    }

    fn log(&self, message: fmt::Arguments<'_>) {
        eprintln!("LineUp: {}: {message}", self.path.display());
    }

    fn queue(&self, mut msg: Message) -> io::Result<u32> {
        ioctl(&self.fd, READ | WRITE, b'a', 5, &mut msg)?;
        Ok(msg.sequence)
    }

    fn transmit(&self, msg: Message) -> Option<u32> {
        let [header, opcode, ..] = msg.bytes;
        match self.queue(msg) {
            Ok(sequence) => Some(sequence),
            Err(err) => {
                self.log(format_args!(
                    "could not queue CEC opcode {:#04x} to logical {}: {err}",
                    opcode,
                    header & 15
                ));
                None
            }
        }
    }

    fn source(&self) -> Option<Source> {
        self.remote.routing.source.filter(|_| self.mask != 0)
    }

    fn start_power_command(&mut self, target: PowerTarget, power: &mut PowerEvents) {
        if self.power_command.is_some() {
            return;
        }
        let source = self.source();
        let route_and_message = self.last_registered_route.zip(target.message(source));
        let Some((route, message)) = route_and_message else {
            power.send("tv_power_failed");
            return;
        };
        if target == PowerTarget::Wake
            && let Some(wake) = &power.wake
            && wake.standby_route.is_some_and(|previous| previous != route)
        {
            power.send("tv_power_failed");
            return;
        }
        let now = Instant::now();
        let mut command = PowerCommand {
            target,
            route,
            deadline: now
                + match target {
                    PowerTarget::Standby => STANDBY_DEADLINE,
                    PowerTarget::Wake => WAKE_DEADLINE,
                },
            stage: PowerStage::Failed,
            tx_ts: None,
            registration: None,
            created_wake: false,
            displaced: false,
        };
        command.stage = match self.queue(message) {
            Ok(sequence) => PowerStage::Sending {
                sequence,
                by: now + POWER_TX_DEADLINE,
                can_retry: target == PowerTarget::Wake && source.is_some(),
            },
            Err(err)
                if target == PowerTarget::Wake
                    && (err.raw_os_error() == Some(libc::EINVAL)
                        || (source.is_some() && err.raw_os_error() == Some(libc::ENONET))) =>
            {
                // HPD can drop between refreshing the local address and sending.
                PowerStage::RetryWake
            }
            Err(err) => {
                self.log(format_args!("could not queue TV {target:?}: {err}"));
                power.send("tv_power_failed");
                return;
            }
        };
        // Any outstanding poll sampled the TV before this request. A late
        // reply from it must not complete or undo the power operation.
        self.power_query = PowerQuery::default();
        self.link_lost_at = None;
        self.deferred_announce = None;
        self.menu_after = None;
        self.remote.routing.auto_pending = false;
        if target == PowerTarget::Wake {
            command.created_wake = power.begin_wake(self.id, route);
            power.invalidate(self.id);
            command.set_registration(source, now);
        }
        self.power_command = Some(command);
    }

    fn fail_power_command(&mut self, power: &mut PowerEvents, reason: &str) {
        if let Some(command) = self.power_command.take() {
            if command.target == PowerTarget::Wake {
                power.wake_failed(self.id, command.created_wake);
            }
            self.log(format_args!("TV {:?} failed: {reason}", command.target));
            power.send("tv_power_failed");
        }
    }

    fn power_sample(
        &mut self,
        state: u8,
        physical: Option<u16>,
        msg: &Message,
        power: &mut PowerEvents,
    ) {
        if self
            .power_command
            .as_ref()
            .is_some_and(|command| physical.is_some_and(|physical| physical != command.route))
        {
            self.fail_power_command(power, "the HDMI route changed");
        }
        let mut confirmed_standby = false;
        if let Some(command) = &mut self.power_command {
            let saw_on = power.wake.as_ref().is_some_and(|wake| wake.saw_on);
            match command.sample(state, msg, saw_on) {
                PowerSample::StandbyConfirmed => {
                    confirmed_standby = true;
                    self.power_command = None;
                }
                PowerSample::WakeInterrupted => {
                    self.fail_power_command(power, "the TV returned to standby");
                }
                PowerSample::Observe => command.observe_wake_status(state, msg),
                PowerSample::Ignore => {
                    // Ignore a sample from before the command, or a stale
                    // status while the TV is still changing power state.
                    self.power_query.observe(Instant::now(), POWER_TO_ON, false);
                    return;
                }
            }
        }
        let new_standby = self.observe_tv_power(state, physical, power);
        if confirmed_standby && !new_standby {
            power.send("tv_standby");
        }
    }

    fn observe_tv_power(
        &mut self,
        state: u8,
        physical: Option<u16>,
        events: &mut PowerEvents,
    ) -> bool {
        let new_standby = events.observe(self.id, physical, state);
        let stop = new_standby || (is_standby(state) && !events.waiting(self.id));
        if self.remote.routing.observe_power(state, stop) {
            let name = match state {
                POWER_ON => "on",
                POWER_STANDBY => "standby",
                POWER_TO_STANDBY => "entering standby",
                _ => "waking",
            };
            self.log(format_args!("TV (logical 0) reports {name}"));
        }
        if stop {
            self.deferred_announce = None;
            self.menu_after = None;
            self.viera_request = VieraRequest::Idle;
            self.remote.held.fill(None);
        }
        let now = Instant::now();
        self.power_query
            .observe(now, state, self.remote.routing.active);
        if let Some(command) = &self.power_command
            && command.target == PowerTarget::Wake
        {
            let next = command
                .verify_at()
                .map_or(now + POWER_QUERY_FAST, |at| at.max(now));
            self.power_query.limit_wait(next);
        }
        new_standby
    }

    fn advance_power_command(&mut self, power: &mut PowerEvents) {
        let Some(command) = &self.power_command else {
            return;
        };
        let now = Instant::now();
        if matches!(command.stage, PowerStage::Failed) {
            self.fail_power_command(power, "CEC transmission was rejected or failed");
            return;
        }
        if command.timed_out(now) {
            self.fail_power_command(power, "timed out waiting for TV or HDMI input");
            return;
        }
        if self
            .remote
            .routing
            .physical
            .is_some_and(|physical| physical != command.route)
        {
            self.fail_power_command(power, "the HDMI route changed");
            return;
        }
        let source = self.source();
        let stage = match (command.target, command.stage) {
            (PowerTarget::Standby, PowerStage::Accepted)
                if self.last_physical == INVALID_PHYSICAL
                    && self
                        .link_lost_at
                        .zip(command.tx_ts)
                        .is_some_and(|(lost, sent)| lost >= sent) =>
            {
                // Some TVs ACK standby, then drop HPD without ever replying to
                // a power query. The ACK alone would not prove standby.
                let route = command.route;
                self.power_command = None;
                if !self.observe_tv_power(POWER_STANDBY, Some(route), power) {
                    power.send("tv_standby");
                }
                return;
            }
            (PowerTarget::Wake, PowerStage::RetryWake) => {
                let message = PowerTarget::Wake.message(source).unwrap();
                let Some(sequence) = self.transmit(message) else {
                    self.fail_power_command(
                        power,
                        "could not retry wake after a CEC address change",
                    );
                    return;
                };
                PowerStage::Sending {
                    sequence,
                    by: now + POWER_TX_DEADLINE,
                    can_retry: false,
                }
            }
            (PowerTarget::Wake, PowerStage::Accepted | PowerStage::Announced { .. }) => {
                let announced = matches!(command.stage, PowerStage::Announced { .. });
                let can_finish = source.is_some() && (announced || command.displaced);
                let selection = power.finish(self.id, can_finish);
                let inferred = selection.is_none()
                    && source.is_some()
                    && command.input_inferred()
                    && power.finish_inferred_wake(self.id);
                if selection.is_some() || inferred {
                    self.power_command = None;
                    if inferred {
                        self.log(format_args!(
                            "TV remained on after Active Source; no explicit TV input confirmation"
                        ));
                    }
                    if announced || selection == Some(Selection::Remote) {
                        if let Some(source) = source {
                            self.remote.routing.activate();
                            self.remote.routing.menu = true;
                            let menu = Message::outgoing(source.logical, TV, &[MENU_STATUS, 0]);
                            let _ = self.transmit(menu);
                        }
                    } else if let Some(Selection::Route(reason)) = selection {
                        self.announce_selected(reason);
                    }
                    return;
                }
                let awake = power.wake.as_ref().is_some_and(|wake| wake.on);
                let Some(source) = source.filter(|_| {
                    command.request_input(now, awake)
                        && self.vendor_probe.is_none()
                        && !self.needs_viera_identity()
                }) else {
                    return;
                };
                // A TV that kept its HDMI link through standby may still know
                // our capabilities and reject unsolicited repeats. The normal
                // VIERA handler answers fresh requests after re-registration.
                if let Some(wake) = &mut power.wake {
                    // The explicit operation owns any input switch. Don't
                    // fail over to the automatic resume announcer afterwards.
                    wake.switch_available = false;
                }
                self.log(format_args!(
                    "requesting TV input for explicit wake at {source}"
                ));
                let Some(sequence) = self.transmit(source.announce()) else {
                    self.fail_power_command(power, "could not queue Active Source");
                    return;
                };
                PowerStage::Announcing {
                    sequence,
                    by: now + POWER_TX_DEADLINE,
                }
            }
            _ => return,
        };
        self.power_command.as_mut().unwrap().stage = stage;
    }

    fn power_query_failed(&mut self, now: Instant, events: &PowerEvents) -> bool {
        let waking = events.waiting(self.id)
            || self.power_command.is_some()
            || self.remote.routing.tv_power == Some(POWER_TO_ON);
        self.power_query.failed(now, waking)
    }

    fn observe_tv_vendor(&mut self, vendor: [u8; 3]) {
        if self.tv_vendor != Some(vendor) {
            self.tv_vendor = Some(vendor);
            let [a, b, c] = vendor;
            self.log(format_args!(
                "TV (logical 0) reports vendor {a:02x}:{b:02x}:{c:02x}"
            ));
        }
        if vendor != PANASONIC {
            self.viera_request = VieraRequest::Idle;
        }
    }

    fn viera_capabilities(&mut self) {
        if self.tv_vendor != Some(PANASONIC) || self.registered_vendor != PANASONIC_VENDOR {
            return;
        }
        let Some(source) = self.remote.routing.source else {
            return;
        };
        // VIERA capability data as documented by libCEC's VL handler.
        // Wait until Linux can report the matching vendor ID before sending it.
        let payload = [
            VENDOR_COMMAND,
            0x10,
            0x02,
            0xff,
            0xff,
            0x00,
            0x05,
            0x05,
            0x45,
            0x55,
            0x5c,
            0x58,
            0x32,
        ];
        // Some VIERA sets request capabilities immediately after our
        // announcement but reject a second copy with Invalid Operand.
        self.viera_request = VieraRequest::Idle;
        if self
            .transmit(Message::outgoing(source.logical, TV, &payload))
            .is_some()
        {
            self.viera_request = VieraRequest::Answered;
            self.log(format_args!(
                "queued VIERA Link remote-control capabilities"
            ));
        }
    }

    fn complete(&mut self, msg: &Message, events: &mut PowerEvents) {
        if let Some(command) = &mut self.power_command
            && command.complete(msg, Instant::now())
        {
            match command.stage {
                PowerStage::Accepted => self.power_query = PowerQuery::default(),
                PowerStage::Announced { verify_at, .. } => {
                    // A poll queued before Active Source cannot corroborate it.
                    self.power_query = PowerQuery {
                        next: Some(verify_at),
                        ..PowerQuery::default()
                    };
                }
                _ => (),
            }
        }
        if self.vendor_probe == Some(msg.sequence) {
            if msg.rx_status == 0 && msg.tx_status & STATUS_OK != 0 {
                return; // A successful transmit is not the reply to the probe.
            }
            self.vendor_probe = None;
            if msg.rx_status == STATUS_OK
                && msg.len == 5
                && msg.bytes[0] == BROADCAST
                && msg.bytes[1] == DEVICE_VENDOR_ID
            {
                self.observe_tv_vendor([msg.bytes[2], msg.bytes[3], msg.bytes[4]]);
            } else if self.tv_vendor.is_none() {
                self.log(format_args!(
                    "no TV vendor ID reply (TX status {:#04x}, RX status {:#04x})",
                    msg.tx_status, msg.rx_status
                ));
            }
            return;
        }
        if let Some(reply) = self.power_query.reply(msg, self.mask) {
            match reply {
                PowerReply::Status(state) => {
                    self.power_sample(state, self.remote.routing.physical, msg, events);
                }
                PowerReply::Failed if self.power_query_failed(Instant::now(), events) => {
                    if msg.rx_status & RX_TIMEOUT != 0 {
                        self.log(format_args!(
                            "TV acknowledged the power query but did not report its state"
                        ));
                    } else if msg.rx_status & RX_FEATURE_ABORT != 0 {
                        self.log(format_args!(
                            "TV declined the power query (Feature Abort reason {:#04x})",
                            msg.bytes[3]
                        ));
                    } else {
                        self.log(format_args!(
                            "no usable TV power reply (TX status {:#04x}, RX status {:#04x})",
                            msg.tx_status, msg.rx_status
                        ));
                    }
                }
                _ => (),
            }
            return;
        }
        if msg.tx_status == 0 {
            return; // A reply to a query invalidated by a CEC route/queue change.
        }
        if msg.tx_status & STATUS_OK == 0 {
            self.log(format_args!("CEC opcode {:#04x} to logical {} failed: TX status {:#04x} (arbitration, NACK, low-drive, error counts {:?})",
                msg.bytes[1], msg.bytes[0] & 15, msg.tx_status, msg.counts));
        } else if msg.bytes[1] == VENDOR_COMMAND {
            self.log(format_args!(
                "CEC bus ACK for VIERA Link capabilities (not proof of acceptance)"
            ));
        } else if msg.bytes[1..3] == [MENU_STATUS, 0] {
            self.log(format_args!("CEC bus ACK for Menu Status (activated)"));
        } else if msg.bytes[1] == ACTIVE_SOURCE {
            // A successful broadcast shows transmission, not a TV response.
            self.log(format_args!(
                "Active Source transmitted (physical {:#06x})",
                u16::from_be_bytes([msg.bytes[2], msg.bytes[3]])
            ));
        }
        if self.menu_after == Some(msg.sequence) {
            self.menu_after = None;
            if msg.tx_status & STATUS_OK != 0 && self.remote.routing.menu {
                // CEC 1.4 Device Menu Control tells the TV it can forward its
                // navigation buttons. Send it only on acquiring the route.
                let _ = self.transmit(Message::outgoing(msg.bytes[0] >> 4, TV, &[MENU_STATUS, 0]));
            }
        }
    }

    fn announce_selected(&mut self, reason: &'static str) {
        let announcement = self.remote.routing.announce(reason);
        self.announce(announcement);
    }

    fn needs_viera_identity(&self) -> bool {
        self.configurable
            && self.tv_vendor == Some(PANASONIC)
            && self.registered_vendor != PANASONIC_VENDOR
    }

    fn announce(&mut self, announcement: Announcement) {
        let Some(source) = self.remote.routing.source else {
            return;
        };
        if self.mask == 0 || self.needs_viera_identity() {
            self.deferred_announce.get_or_insert(announcement);
            return;
        }
        let Announcement {
            reason,
            enable_menu,
        } = announcement;
        if enable_menu && self.viera_request != VieraRequest::Answered {
            self.viera_capabilities();
        }
        self.log(format_args!(
            "announcing Active Source for {source}: {reason}"
        ));
        let sequence = self.transmit(source.announce());
        if enable_menu {
            self.menu_after = sequence;
        }
    }

    fn clear_power_registration(&mut self) {
        if let Some(command) = &mut self.power_command {
            command.set_registration(None, Instant::now());
        }
    }

    fn sync_power_registration(&mut self, source: Option<Source>, power: &mut PowerEvents) {
        if let Some(command) = &mut self.power_command
            && command.set_registration(source, Instant::now())
        {
            power.invalidate(self.id);
            self.power_query = PowerQuery::default();
        }
    }

    fn power_displaced(&mut self, power: &mut PowerEvents) {
        if let Some(command) = &mut self.power_command
            && command.target == PowerTarget::Wake
            && power.wake.as_ref().is_some_and(|wake| wake.saw_on)
        {
            command.displaced = true;
        }
        power.displace(self.id);
    }

    fn refresh_route(&mut self, power: &mut PowerEvents) -> io::Result<()> {
        let previous = self.remote.routing.physical;
        self.refresh()?;
        if self.remote.routing.physical != previous {
            power.invalidate(self.id);
        }
        Ok(())
    }

    fn drain_events(&mut self, power: &mut PowerEvents) -> io::Result<AdapterEvents> {
        let mut events = AdapterEvents::default();
        for _ in 0..64 {
            let mut event = Event::default();
            match ioctl(&self.fd, READ | WRITE, b'a', 7, &mut event) {
                Ok(()) => (),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
            match event.event {
                EVENT_STATE_CHANGE => {
                    events.refresh = true;
                    let previous = self.last_physical;
                    let Some(physical) = event.physical_change(&mut self.last_physical) else {
                        continue;
                    };
                    let dropped = event.flags & EVENT_DROPPED != 0;
                    let disconnected = physical == INVALID_PHYSICAL && previous != physical;
                    if disconnected {
                        if !events.hotplug && !dropped {
                            events.standby = Some(StandbyWindow {
                                physical: self.remote.routing.physical,
                                mask: self.mask,
                                after: self.route_changed_at,
                                through: event.ts,
                            });
                        }
                        events.disconnected = true;
                    }
                    self.link_lost_at = (disconnected
                        && !dropped
                        && self
                            .power_command
                            .as_ref()
                            .is_some_and(|cmd| cmd.route == previous))
                    .then_some(event.ts);
                    if dropped {
                        // A missing transition could be a competing input
                        // change. Treat the current route as unconfirmed.
                        events.standby = None;
                        self.power_displaced(power);
                        self.remote.routing.displaced();
                    }
                    events.hotplug = true;
                    self.route_changed_at = self.route_changed_at.max(event.ts);
                    self.clear_power_registration();
                    power.invalidate(self.id);
                    self.update_source(None);
                    self.remote.routing.set_physical(None);
                }
                EVENT_LOST_MESSAGES => {
                    events.standby = None;
                    self.route_changed_at = self.route_changed_at.max(event.ts);
                    self.power_displaced(power);
                    self.clear_power_registration();
                    power.invalidate(self.id);
                    self.remote.routing.stop();
                    self.remote.routing.auto_pending = false;
                    self.remote.held.fill(None);
                    // A lost completion must not leave discovery pending.
                    self.vendor_probe = None;
                    self.remote.routing.tv_power = None;
                    self.power_query = PowerQuery::default();
                    self.deferred_announce = None;
                    self.menu_after = None;
                    self.log(format_args!("kernel dropped {} CEC messages", event.raw[0]));
                }
                _ => (),
            }
        }
        Ok(events)
    }

    fn drain_messages(
        &mut self,
        power: &mut PowerEvents,
        events: &AdapterEvents,
    ) -> io::Result<()> {
        for _ in 0..64 {
            let mut msg = Message::default();
            match ioctl(&self.fd, READ | WRITE, b'a', 6, &mut msg) {
                Ok(()) => (),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
            if msg.sequence != 0 {
                self.complete(&msg, power);
            } else if msg.rx_ts > self.route_changed_at {
                self.dispatch(&msg, power);
            } else if let Some(window) = &events.standby
                && let Some(state) = window.state(&msg)
            {
                self.power_sample(state, window.physical, &msg, power);
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, msg: &Message, power: &mut PowerEvents) {
        let was_displaced = self.remote.routing.displaced.is_some();
        match self.remote.event(msg, self.mask) {
            Some(Action::TvPower(state)) => {
                self.power_sample(state, self.remote.routing.physical, msg, power);
            }
            Some(Action::Selected(reason)) => {
                if power.waiting(self.id) {
                    power.select(self.id, Selection::Route(reason));
                } else if self.mask != 0 && self.power_command.is_none() {
                    self.announce_selected(reason);
                }
            }
            Some(Action::Displaced) => {
                self.power_displaced(power);
                self.deferred_announce = None;
                self.menu_after = None;
                self.power_query.inactive(Instant::now());
                if !was_displaced && self.remote.routing.displaced.is_some() {
                    self.log(format_args!(
                        "CEC bus selected another source; not reclaiming the input"
                    ));
                }
            }
            Some(Action::Key(key)) => {
                if power.send_key(self.id, msg, key) && !self.saw_key {
                    self.saw_key = true;
                    self.log(format_args!(
                        "first CEC remote key: {key} (logical {} to {}, opcode {:#04x})",
                        msg.bytes[0] >> 4,
                        msg.bytes[0] & 15,
                        msg.bytes[1]
                    ));
                }
            }
            Some(Action::TvAbort(opcode, reason)) => {
                if let Some(command) = &mut self.power_command
                    && command.target.opcode() == opcode
                    && command.tx_ts.is_some_and(|ts| msg.rx_ts >= ts)
                {
                    command.stage = PowerStage::Failed;
                }
                self.log(format_args!(
                    "TV rejected CEC opcode {opcode:#04x} (Feature Abort reason {reason:#04x})"
                ));
            }
            Some(Action::Announce(announcement)) => {
                if self.power_command.is_none() {
                    self.announce(announcement);
                }
            }
            Some(Action::Reply(msg)) => {
                let _ = self.transmit(msg);
            }
            Some(Action::TvVendor(vendor)) => self.observe_tv_vendor(vendor),
            Some(Action::VieraCapabilitiesRequested) => {
                if self.viera_request == VieraRequest::Idle
                    && self.tv_vendor.is_none_or(|vendor| vendor == PANASONIC)
                {
                    self.viera_request = VieraRequest::Pending;
                }
            }
            None if !self.saw_unmapped_key
                && !self.saw_key
                && msg.rx_status == STATUS_OK
                && (3..=16).contains(&msg.len)
                && msg.bytes[1] == USER_CONTROL_PRESSED
                && msg.bytes[0] >> 4 == TV
                && self.mask & (1 << (msg.bytes[0] & 15)) != 0
                && key(msg.bytes[2]).is_none() =>
            {
                self.saw_unmapped_key = true;
                self.log(format_args!(
                    "TV sends CEC remote commands; ignored unsupported key {:#04x}",
                    msg.bytes[2]
                ));
            }
            None => (),
        }
    }

    fn drain(
        &mut self,
        ready: i16,
        power: &mut PowerEvents,
        resume_requested: &AtomicBool,
    ) -> io::Result<()> {
        if ready & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let events = if ready & libc::POLLPRI != 0 {
            self.drain_events(power)?
        } else {
            AdapterEvents::default()
        };
        if events.refresh || self.claim_retry.due(Instant::now()) {
            self.refresh_route(power)?;
        }
        self.sync_power_registration(self.source(), power);
        if ready & libc::POLLIN != 0 || events.disconnected {
            self.drain_messages(power, &events)?;
        }
        if self
            .power_command
            .as_ref()
            .is_some_and(|cmd| matches!(cmd.stage, PowerStage::RetryWake))
        {
            self.refresh_route(power)?;
            self.sync_power_registration(self.source(), power);
        }
        self.advance_power_command(power);
        if events.hotplug {
            power.hotplug();
        }
        self.after_receive(power, resume_requested)
    }

    fn after_receive(
        &mut self,
        power: &mut PowerEvents,
        resume_requested: &AtomicBool,
    ) -> io::Result<()> {
        if self.power_command.is_none()
            && let Some(Selection::Route(reason)) = power.finish(self.id, self.mask != 0)
        {
            self.announce_selected(reason);
        }
        if let Some(source) = self.source() {
            if self.power_command.is_none()
                && let Some(request) =
                    power.input_request(self.id, source, resume_requested.load(Ordering::Acquire))
            {
                // A one-shot input request, not evidence that the TV selected it.
                // Don't set active or answer Request Active Source as a result.
                self.log(format_args!(
                    "requesting TV input for standby resume at {source}"
                ));
                let _ = self.transmit(request);
            }
            if !self.vendor_probe_started {
                self.vendor_probe_started = true;
                if self.tv_vendor.is_none() {
                    let mut probe = Message::outgoing(source.logical, TV, &[GIVE_DEVICE_VENDOR_ID]);
                    probe.reply = DEVICE_VENDOR_ID;
                    self.vendor_probe = self.transmit(probe);
                }
            }
            if self.configurable && self.registered_vendor != self.desired_vendor() {
                self.refresh()?;
                return Ok(());
            }
            if self.needs_viera_identity() {
                return Ok(()); // The power query is still pending.
            }
            if self.registered_vendor == PANASONIC_VENDOR
                && self.viera_request == VieraRequest::Pending
            {
                self.viera_capabilities();
            }
            if self.power_command.is_none()
                && let Some(announcement) = self.deferred_announce.take()
                && self.remote.routing.active
            {
                self.announce(announcement);
            }
            // Wait for vendor discovery so a VIERA TV gets its identity before
            // the first automatic announcement, and honor queued route changes.
            if self.power_command.is_none()
                && !power.saw_standby
                && self.vendor_probe.is_none()
                && let Some(announcement) = self.remote.routing.automatic()
            {
                self.announce(announcement);
            }
            let now = Instant::now();
            if self
                .power_command
                .as_ref()
                .is_none_or(|cmd| cmd.tx_ts.is_some() && !cmd.tx_pending())
                && self.power_query.due(now)
            {
                // A read-only query, never Image/Text View On or a power key.
                let mut probe = Message::outgoing(source.logical, TV, &[GIVE_DEVICE_POWER_STATUS]);
                probe.reply = REPORT_POWER_STATUS;
                match self.queue(probe) {
                    Ok(sequence) => self.power_query.started(sequence),
                    Err(err) => {
                        if self.power_query_failed(now, power) {
                            self.log(format_args!("could not queue TV power query: {err}"));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn describe(fd: &File) -> io::Result<String> {
    let caps = caps(fd)?;
    let a = addresses(fd)?;
    let physical = physical(fd)?;
    let driver = c_string(&caps.driver);
    let state = if caps.capabilities & TRANSMIT == 0
        || (caps.capabilities & LOG_ADDRS == 0 && a.count == 0)
    {
        "raw follower unavailable"
    } else if a.count > 0 && !a.lineup_playback() {
        "busy (configured by another client)"
    } else if physical == INVALID_PHYSICAL {
        "waiting for HDMI/physical address"
    } else if let Some(source) = Source::registered(physical, a.mask) {
        return Ok(format!(
            "playback address registered at {source} (raw remote messages), {driver}, caps {}",
            caps.capabilities
        ));
    } else if a.count != 0 && a.flags & CONFIG_FAILED != 0 {
        "could not claim a playback address"
    } else if a.count > 0 {
        "claiming a playback address"
    } else {
        "available (not registered)"
    };
    Ok(format!("{state}, {driver}, caps {}", caps.capabilities))
}

pub(super) fn status() -> String {
    let adapters = numbered("/dev", "cec");
    if adapters.is_empty() {
        return "No CEC adapter".into();
    }
    adapters
        .iter()
        .map(|path| {
            let status = open_node(path)
                .and_then(|fd| describe(&fd))
                .unwrap_or_else(|err| node_status(&err).into());
            format!("{}: {status}", path.display())
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn sync_power_control(adapters: &[Adapter], power: &mut PowerEvents) {
    // Stay bound to the same adapter across standby/HPD loss and address
    // reclaims. Never transmit a user's command to all adapters or guess
    // which TV is theirs when multiple unbound buses are registered.
    let adapter = if let Some(id) = power.control
        && let Some(adapter) = adapters.iter().find(|adapter| adapter.id == id)
        && (adapter.source().is_some()
            || adapter.remote.routing.source.is_some()
            || adapter.power_command.is_some()
            || power.waiting(id))
    {
        Some(adapter)
    } else {
        let mut registered = adapters.iter().filter(|adapter| adapter.source().is_some());
        registered.next().filter(|adapter| {
            registered.next().is_none()
                && power.wake.as_ref().is_none_or(|wake| wake.id == adapter.id)
        })
    };
    power.set_control(adapter.map(|adapter| adapter.id));
    if let Some(adapter) = adapter
        && adapter.remote.routing.tv_power == Some(POWER_ON)
        && adapter.power_command.is_none()
    {
        power.confirm_on(adapter.id);
    }
}

pub(super) fn listen(tx: Sender<String>, resume_requested: Arc<AtomicBool>) -> Sender<bool> {
    let (commands, mut requests) = mpsc::channel(1);
    // The controller drops the receiver on stop, and Tokio waits for this
    // worker to release its adapters before the runtime exits.
    drop(tokio::task::spawn_blocking(move || {
        let mut adapters: Vec<Adapter> = Vec::new();
        let mut poll_fds = Vec::new();
        let mut open_failures = HashMap::new();
        let mut power = PowerEvents::new(tx);
        let mut rescan = Instant::now();
        'listen: while !power.tx.is_closed() {
            power.flush();
            if Instant::now() >= rescan {
                let nodes = numbered("/dev", "cec");
                let single_adapter = nodes.len() == 1;
                open_failures.retain(|path, _| nodes.contains(path));
                for path in nodes {
                    if power.tx.is_closed() {
                        break 'listen;
                    }
                    if adapters.iter().any(|a| a.path == path) {
                        continue;
                    }
                    match Adapter::open(&path) {
                        Ok(adapter) => {
                            open_failures.remove(&path);
                            adapters.push(adapter);
                        }
                        Err(err) => {
                            let errno = err.raw_os_error();
                            if open_failures.get(&path) != Some(&errno) {
                                eprintln!(
                                    "LineUp: {}: could not start CEC follower: {err}",
                                    path.display()
                                );
                                open_failures.insert(path, errno);
                            }
                        }
                    }
                }
                // Busy and inaccessible adapters also make this association ambiguous.
                if adapters.iter().any(|a| a.userspace_physical) {
                    let hdmi = single_adapter.then(single_hdmi_address).flatten();
                    for a in adapters.iter_mut().filter(|a| a.userspace_physical) {
                        if let Err(err) = a.update_physical(hdmi) {
                            a.log(format_args!(
                                "could not set CEC physical address from HDMI EDID: {err}"
                            ));
                        }
                    }
                }
                rescan = Instant::now() + Duration::from_secs(3);
            }
            poll_fds.clear();
            poll_fds.extend(adapters.iter().map(|a| libc::pollfd {
                fd: a.fd.as_raw_fd(),
                events: libc::POLLIN | libc::POLLPRI,
                revents: 0,
            }));
            // Poll also handles an empty descriptor list. Tick while idle so
            // commands and their deadlines don't depend on CEC traffic.
            let timeout = if !power.pending.is_empty() {
                50
            } else if power.control.is_some() {
                100
            } else {
                500
            };
            let ready = unsafe {
                libc::poll(
                    poll_fds.as_mut_ptr(),
                    poll_fds.len() as libc::nfds_t,
                    timeout,
                )
            };
            if ready >= 0 && !power.tx.is_closed() {
                let mut pos = 0;
                adapters.retain_mut(|a| {
                    let events = poll_fds[pos].revents;
                    pos += 1;
                    if let Err(err) = a.drain(events, &mut power, &resume_requested) {
                        a.fail_power_command(&mut power, "CEC adapter was disconnected");
                        power.invalidate(a.id);
                        a.log(format_args!("CEC follower stopped, will reopen: {err}"));
                        return false;
                    }
                    true
                });
                if let Ok(wake) = requests.try_recv() {
                    let target = if wake {
                        PowerTarget::Wake
                    } else {
                        PowerTarget::Standby
                    };
                    if let Some(adapter) = adapters.iter_mut().find(|a| Some(a.id) == power.control)
                    {
                        adapter.start_power_command(target, &mut power);
                    } else {
                        power.send("tv_power_failed");
                    }
                }
                sync_power_control(&adapters, &mut power);
            }
        }

        // The nonblocking clear ioctl can return EBUSY while the kernel is
        // still claiming an address. Give all adapters one shared deadline.
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        loop {
            adapters.retain_mut(|a| {
                a.release()
                    .is_err_and(|err| err.raw_os_error() == Some(libc::EBUSY))
            });
            if adapters.is_empty() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                eprintln!("LineUp: CEC configuration still busy at shutdown");
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }));
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(frame: &[u8], ms: u64) -> Message {
        let mut message = Message {
            len: frame.len() as u32,
            rx_ts: ms * 1_000_000,
            rx_status: 1,
            ..Default::default()
        };
        message.bytes[..frame.len()].copy_from_slice(frame);
        message
    }

    #[test]
    fn cec_ioctl_layout_matches_linux_uapi() {
        assert_eq!(size_of::<Caps>(), 76);
        assert_eq!(size_of::<Addresses>(), 92);
        assert_eq!(size_of::<Message>(), 56);
        assert_eq!(size_of::<Event>(), 80);
    }

    #[test]
    fn cec_signature_distinguishes_other_configurations_with_the_same_name() {
        for vendor in [NO_VENDOR, PANASONIC_VENDOR] {
            let mut a = Addresses::playback(vendor);
            a.flags = CONFIG_FAILED;
            assert!(a.lineup_playback());
            a.flags |= 1 << 1; // Kernel remote-control passthrough enabled.
            assert!(!a.lineup_playback());
        }
        assert!(!Addresses::playback(0x0000f0).lineup_playback());
    }

    #[test]
    fn cleared_playback_configuration_is_reclaimed_despite_stale_failure() {
        let mut retry = ClaimRetry::default();
        let empty = Addresses {
            flags: CONFIG_FAILED,
            ..Default::default()
        };
        let now = Instant::now();
        assert!(retry.should_claim(&empty, true, now));
        assert!(retry.should_claim(&empty, false, now));
        assert!(!retry.due(now));
    }

    #[test]
    fn failed_playback_poll_retries_without_hotplug_and_backs_off_until_registered() {
        let mut retry = ClaimRetry::default();
        let mut a = Addresses::playback(PANASONIC_VENDOR);
        let mut now = Instant::now();
        for delay in [2, 4, 8, 16, 32, 64, 64] {
            a.flags = CONFIG_FAILED;
            assert!(!retry.should_claim(&a, true, now));
            now += Duration::from_secs(delay);
            assert!(!retry.should_claim(&a, true, now - Duration::from_millis(1)));
            assert!(retry.due(now));
            assert!(retry.should_claim(&a, true, now));
            a.flags = 0;
            assert!(!retry.should_claim(&a, true, now));
            assert!(!retry.due(now));
        }
        a.mask = 1 << 4;
        assert!(!retry.should_claim(&a, true, now));
        a.mask = 0;
        a.flags = CONFIG_FAILED;
        assert!(!retry.should_claim(&a, true, now));
        assert!(retry.due(now + Duration::from_secs(2)));
        assert!(!retry.should_claim(&a, false, now));
        assert!(!retry.due(now + Duration::from_secs(100)));
    }

    #[test]
    fn hotplug_requires_a_real_physical_change_not_initial_or_logical_reclaim() {
        let mut physical = 0x1000u16;
        let [a, b] = physical.to_ne_bytes();
        let mut event = Event {
            flags: EVENT_INITIAL_STATE,
            ..Default::default()
        };
        event.raw[0] = u32::from_ne_bytes([0xff, 0xff, 0, 0]);
        assert_eq!(event.physical_change(&mut physical), None);
        event.flags = 0;
        assert_eq!(event.physical_change(&mut physical), Some(INVALID_PHYSICAL));
        assert_eq!(event.physical_change(&mut physical), None);
        event.raw[0] = u32::from_ne_bytes([a, b, 0, 0]);
        assert_eq!(event.physical_change(&mut physical), Some(0x1000));
        event.raw[0] = u32::from_ne_bytes([a, b, 0x10, 0]);
        assert_eq!(event.physical_change(&mut physical), None);

        // Linux can coalesce a disconnect/reconnect into an identical state.
        event.flags = EVENT_DROPPED;
        assert_eq!(event.physical_change(&mut physical), Some(0x1000));
    }

    #[test]
    fn standby_before_hpd_loss_must_belong_to_the_previous_route() {
        let window = StandbyWindow {
            physical: Some(0x1000),
            mask: 1 << 8,
            after: 10_000_000,
            through: 20_000_000,
        };
        for (frame, time, expected) in [
            ([0x08, REPORT_POWER_STATUS, POWER_TO_STANDBY], 10, None),
            (
                [0x08, REPORT_POWER_STATUS, POWER_TO_STANDBY],
                20,
                Some(POWER_TO_STANDBY),
            ),
            ([0x08, REPORT_POWER_STATUS, POWER_TO_STANDBY], 21, None),
            ([0x04, REPORT_POWER_STATUS, POWER_STANDBY], 15, None),
            ([0x08, REPORT_POWER_STATUS, POWER_ON], 15, None),
            (
                [0x0f, REPORT_POWER_STATUS, POWER_STANDBY],
                15,
                Some(POWER_STANDBY),
            ),
        ] {
            assert_eq!(window.state(&msg(&frame, time)), expected);
        }
    }

    #[test]
    fn usb_address_comes_only_from_a_valid_hdmi_vendor_block() {
        let mut edid = [0u8; 256];
        edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        edid[126] = 1;
        edid[128..138].copy_from_slice(&[2, 3, 10, 0, (3 << 5) | 5, 3, 12, 0, 0x21, 0]);
        for end in [127, 255] {
            edid[end] = 0u8.wrapping_sub(
                edid[end - 127..end]
                    .iter()
                    .copied()
                    .fold(0u8, u8::wrapping_add),
            );
        }
        assert_eq!(edid_address(&edid), Some(0x2100));
        assert_eq!(edid_address(&edid[..255]), None);
        edid[137] ^= 1;
        assert_eq!(edid_address(&edid), None);
        edid[255] = edid[255].wrapping_sub(1);
        assert_eq!(edid_address(&edid), None); // 2.1.0.1 is not a valid route.
    }

    #[test]
    fn input_requires_a_received_frame_to_our_playback_address() {
        let mut r = Remote::default();
        let mask = 1 << 8;
        for frame in [
            &[0x04, 0x44, 0x00][..], // Not our address.
            &[0x0f, 0x44, 0x00],     // Wrong addressing mode.
            &[0xf8, 0x44, 0x00],     // Unregistered initiator.
            &[0x88, 0x44, 0x00],     // From our own address.
            &[0x08, 0x44],           // Missing command.
            &[0x08, 0x44, 0x00, 0],  // Unexpected operand.
            &[0x08, 0x44, 0x40],     // Power.
        ] {
            assert_eq!(r.event(&msg(frame, 0), mask), None, "{frame:?}");
        }
        let mut m = msg(&[0x08, 0x44, 0x00], 0);
        m.sequence = 4;
        assert_eq!(r.event(&m, mask), None);
        m.sequence = 0;
        m.rx_status = 2;
        assert_eq!(r.event(&m, mask), None);
        m.rx_status = 1;
        assert_eq!(r.event(&m, mask), Some(Action::Key("ok")));
    }

    #[test]
    fn only_valid_tv_frames_report_power_in_both_addressing_modes() {
        let mut r = Remote::default();
        let mask = 1 << 8;
        for header in [0x08, 0x0f] {
            assert_eq!(
                r.event(&msg(&[header, 0x36], 0), mask),
                Some(Action::TvPower(POWER_STANDBY))
            );
            for state in 0..=3 {
                assert_eq!(
                    r.event(&msg(&[header, 0x90, state], 0), mask),
                    Some(Action::TvPower(state))
                );
            }
            assert_eq!(
                r.event(&msg(&[header, 0xa0, 0x00, 0x80, 0x45, 0x06, 0x05], 0), mask),
                Some(Action::TvPower(POWER_ON))
            );
        }
        for frame in [
            &[0x04, 0x36][..],                     // Directed elsewhere.
            &[0x58, 0x36],                         // Audio system is not the TV.
            &[0x4f, 0x36],                         // Another playback device.
            &[0x0f, 0x36, 0],                      // Standby has no operand.
            &[0x0f, 0x90],                         // Missing power state.
            &[0x08, 0x90, 4],                      // Invalid power state.
            &[0x58, 0x90, 0],                      // Non-TV status.
            &[0x0f, 0x90, 0, 0],                   // Unexpected operand.
            &[0x0f, 0x85],                         // A routing query isn't power evidence.
            &[0x08, 0x44, 0x6d],                   // Power-on function is a key, not status.
            &[0x08, 0xa0, 0, 0x80, 0x45, 0x20, 1], // VIERA 0x20 is broadcast only.
        ] {
            assert_eq!(r.event(&msg(frame, 0), mask), None, "{frame:?}");
        }
        assert_eq!(
            r.event(&msg(&[0x0f, 0xa0, 0, 0x80, 0x45, 0x20, 0], 0), 0),
            Some(Action::TvPower(POWER_ON))
        ); // Wake broadcast while the playback address is not registered.
        assert_eq!(r.event(&msg(&[0x08, 0x36], 0), 0), None);
    }

    const TEST_ADAPTER: AdapterId = AdapterId {
        device: 1,
        driver: [0; 32],
        name: [1; 32],
    };
    const TEST_ROUTE: u16 = 0x1000;

    fn power_command(target: PowerTarget, now: Instant) -> PowerCommand {
        PowerCommand {
            target,
            route: TEST_ROUTE,
            deadline: now
                + match target {
                    PowerTarget::Standby => STANDBY_DEADLINE,
                    PowerTarget::Wake => WAKE_DEADLINE,
                },
            stage: PowerStage::Sending {
                sequence: 7,
                by: now + POWER_TX_DEADLINE,
                can_retry: target == PowerTarget::Wake,
            },
            tx_ts: None,
            registration: None,
            created_wake: false,
            displaced: false,
        }
    }

    #[test]
    fn power_commands_target_only_the_tv_including_wake_without_a_playback_la() {
        let source = Source::registered(TEST_ROUTE, 1 << 8).unwrap();
        let wake = PowerTarget::Wake.message(Some(source)).unwrap();
        let standby = PowerTarget::Standby.message(Some(source)).unwrap();
        let wake_unregistered = PowerTarget::Wake.message(None).unwrap();
        assert_eq!(&wake.bytes[..wake.len as usize], &[0x80, IMAGE_VIEW_ON]);
        assert_eq!(&standby.bytes[..standby.len as usize], &[0x80, STANDBY]);
        assert_eq!(
            &wake_unregistered.bytes[..wake_unregistered.len as usize],
            &[0xf0, IMAGE_VIEW_ON],
        );
        assert!(PowerTarget::Standby.message(None).is_none());
    }

    #[test]
    fn standby_ack_does_not_confirm_standby_and_old_or_contradictory_reports_cannot() {
        let now = Instant::now();
        let mut command = power_command(PowerTarget::Standby, now);
        let mut standby = msg(&[0x04, REPORT_POWER_STATUS, POWER_STANDBY], 10);
        let on = msg(&[0x04, REPORT_POWER_STATUS, POWER_ON], 11);
        assert_eq!(
            command.sample(POWER_STANDBY, &standby, false),
            PowerSample::Ignore
        );

        let mut ack = Message {
            sequence: 6,
            tx_ts: standby.rx_ts + 1,
            tx_status: STATUS_OK,
            ..Message::default()
        };
        assert!(!command.complete(&ack, now));
        assert!(command.timed_out(now + POWER_TX_DEADLINE));
        ack.sequence = 7;
        assert!(command.complete(&ack, now));
        assert!(!command.timed_out(now + POWER_TX_DEADLINE));
        assert_eq!(
            command.sample(POWER_STANDBY, &standby, false),
            PowerSample::Ignore
        );
        assert_eq!(command.sample(POWER_ON, &on, true), PowerSample::Ignore);
        standby.rx_ts = on.rx_ts;
        assert_eq!(
            command.sample(POWER_STANDBY, &standby, false),
            PowerSample::StandbyConfirmed,
        );
        assert!(command.timed_out(now + STANDBY_DEADLINE));
    }

    #[test]
    fn wake_retries_an_aborted_registered_send_only_once_and_preserves_remote_standby() {
        let now = Instant::now();
        let mut command = power_command(PowerTarget::Wake, now);
        let mut completion = Message {
            sequence: 7,
            tx_status: TX_ABORTED,
            ..Message::default()
        };
        assert!(command.complete(&completion, now));
        assert!(matches!(command.stage, PowerStage::RetryWake));

        command.stage = PowerStage::Sending {
            sequence: 8,
            by: now + POWER_TX_DEADLINE,
            can_retry: false,
        };
        assert!(!command.complete(&completion, now));
        completion.sequence = 8;
        assert!(command.complete(&completion, now));
        assert!(matches!(command.stage, PowerStage::Failed));

        let mut command = power_command(PowerTarget::Wake, now);
        let standby = msg(&[0x0f, STANDBY], 10);
        assert_eq!(
            command.sample(POWER_STANDBY, &standby, false),
            PowerSample::WakeInterrupted,
        );
        let report = msg(&[0x04, REPORT_POWER_STATUS, POWER_STANDBY], 11);
        let on = msg(&[0x04, REPORT_POWER_STATUS, POWER_ON], 12);
        completion.sequence = 7;
        completion.tx_status = STATUS_OK;
        completion.tx_ts = standby.rx_ts;
        assert!(command.complete(&completion, now));
        assert_eq!(
            command.sample(POWER_STANDBY, &report, false),
            PowerSample::Ignore
        );
        assert_eq!(command.sample(POWER_ON, &on, false), PowerSample::Observe);
        assert_eq!(
            command.sample(POWER_STANDBY, &report, true),
            PowerSample::WakeInterrupted,
        );
    }

    #[test]
    fn explicit_input_request_waits_for_tv_on_and_a_settled_registration() {
        let now = Instant::now();
        let mut command = power_command(PowerTarget::Wake, now);
        command.stage = PowerStage::Accepted;
        let source = Source::registered(TEST_ROUTE, 1 << 4);
        assert!(command.set_registration(source, now));
        assert!(!command.request_input(now, true));
        let settled = now + WAKE_LINK_SETTLE;
        assert!(!command.request_input(settled, false));
        assert!(command.request_input(settled, true));

        assert!(command.set_registration(None, settled));
        assert!(command.set_registration(source, settled));
        assert!(!command.request_input(settled, true));
        assert!(command.request_input(settled + WAKE_LINK_SETTLE, true));
        command.displaced = true;
        assert!(!command.request_input(settled + WAKE_LINK_SETTLE, true));
    }

    #[test]
    fn echoed_route_is_optional_only_for_corroborated_explicit_wake() {
        let now = Instant::now();
        let mut command = power_command(PowerTarget::Wake, now);
        let source = Source::registered(TEST_ROUTE, 1 << 4);
        assert!(command.set_registration(source, now));
        let settled = now + WAKE_LINK_SETTLE;
        command.stage = PowerStage::Announcing {
            sequence: 10,
            by: settled + POWER_TX_DEADLINE,
        };
        let broadcast = Message {
            sequence: 10,
            tx_status: STATUS_OK,
            tx_ts: 2_000_000_000,
            ..Message::default()
        };
        assert!(command.complete(&broadcast, settled));
        assert!(!command.input_inferred());

        let mut query = PowerQuery::default();
        let verify_at = command.verify_at().unwrap();
        query.observe(settled, POWER_ON, false);
        query.limit_wait(verify_at);
        assert!(!query.due(verify_at - Duration::from_millis(1)));
        assert!(query.due(verify_at));

        let mut report = msg(&[0x04, REPORT_POWER_STATUS, POWER_ON], 3_499);
        report.sequence = 11;
        command.observe_wake_status(POWER_ON, &report);
        assert!(!command.input_inferred());
        report.rx_ts += 1_000_000;
        let mut vendor = msg(
            &[0x04, VENDOR_COMMAND_WITH_ID, 0, 0x80, 0x45, 0x06, 0x04],
            3_500,
        );
        assert_eq!(vendor.tv_power(1 << 4), None);
        vendor.sequence = 11;
        command.observe_wake_status(POWER_ON, &vendor);
        assert!(!command.input_inferred());

        report.sequence = 0;
        command.observe_wake_status(POWER_ON, &report);
        assert!(!command.input_inferred());
        report.sequence = 11;
        command.observe_wake_status(POWER_ON, &report);
        assert!(command.input_inferred());
        command.displaced = true;
        assert!(!command.input_inferred());
        command.displaced = false;
        assert!(command.set_registration(None, verify_at));
        assert!(command.set_registration(source, verify_at));
        command.observe_wake_status(POWER_ON, &report);
        assert!(!command.input_inferred());
    }

    #[test]
    fn an_active_source_broadcast_is_not_tv_input_proof() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let mut remote = Remote::default();
        let mask = 1 << 4;
        let source = Source::registered(TEST_ROUTE, mask).unwrap();
        remote.routing.update(Some(source));
        power.set_control(Some(TEST_ADAPTER));
        assert_eq!(rx.try_recv().unwrap(), "tv_ready");
        assert!(power.begin_wake(TEST_ADAPTER, TEST_ROUTE));

        // A transmitted Active Source is not itself proof of the TV's input.
        let announced = source.announce();
        assert_eq!(
            wake_frame(
                &mut power,
                &mut remote,
                mask,
                &announced.bytes[..announced.len as usize],
                1
            ),
            None,
        );
        let on = [0x04, REPORT_POWER_STATUS, POWER_ON];
        assert_eq!(wake_frame(&mut power, &mut remote, mask, &on, 2), None);
        assert_eq!(rx.try_recv().unwrap(), "tv_wait_input");
        // Another device can't select our input via Set Stream Path.
        let other_path = [0x5f, SET_STREAM_PATH, 0x10, 0];
        assert_eq!(
            wake_frame(&mut power, &mut remote, mask, &other_path, 3),
            None
        );
        assert!(rx.try_recv().is_err());

        let path = [0x0f, SET_STREAM_PATH, 0x10, 0];
        assert_eq!(
            wake_frame(&mut power, &mut remote, mask, &path, 4),
            Some(Selection::Route("TV Set Stream Path")),
        );
        assert_eq!(rx.try_recv().unwrap(), "tv_on");
    }

    fn wake_frame(
        power: &mut PowerEvents,
        remote: &mut Remote,
        mask: u16,
        frame: &[u8],
        ms: u64,
    ) -> Option<Selection> {
        let message = msg(frame, ms);
        match remote.event(&message, mask) {
            Some(Action::TvPower(state)) => {
                let edge = power.observe(TEST_ADAPTER, remote.routing.physical, state);
                remote.routing.observe_power(state, edge);
            }
            Some(Action::Selected(reason)) => power.select(TEST_ADAPTER, Selection::Route(reason)),
            Some(Action::Displaced) => power.displace(TEST_ADAPTER),
            Some(Action::Key(key)) => {
                power.targeted_key(TEST_ADAPTER, &message, key);
            }
            _ => {}
        }
        let selection = power.finish(TEST_ADAPTER, mask != 0);
        if let Some(Selection::Route(reason)) = selection {
            remote.routing.announce(reason);
        }
        selection
    }

    #[test]
    fn panasonic_wakes_with_power_and_selection_in_either_order() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let mut remote = Remote::default();
        let mask = 1 << 4;
        remote.routing.update(Source::registered(TEST_ROUTE, mask));
        let standby = [0x0f, STANDBY];
        let on = [0x04, REPORT_POWER_STATUS, POWER_ON];
        let route = [0x0f, ROUTING_CHANGE, 0x00, 0x00, 0x10, 0x00];
        let path = [0x0f, SET_STREAM_PATH, 0x10, 0x00];

        // First cycle: report On at +21s, then select the Pi at +34s.
        wake_frame(&mut power, &mut remote, mask, &standby, 0);
        assert_eq!(rx.try_recv().unwrap(), "tv_standby");
        wake_frame(&mut power, &mut remote, mask, &on, 21_000);
        assert_eq!(rx.try_recv().unwrap(), "tv_wait_input");
        assert!(rx.try_recv().is_err());
        wake_frame(&mut power, &mut remote, mask, &route, 34_000);
        wake_frame(&mut power, &mut remote, mask, &path, 34_001);
        assert_eq!(rx.try_recv().unwrap(), "tv_on");
        assert!(rx.try_recv().is_err());

        // Second cycle: Routing Change at +12s, On at +13s,
        // followed by Set Stream Path and another pair of routing messages.
        wake_frame(&mut power, &mut remote, mask, &standby, 44_000);
        assert_eq!(rx.try_recv().unwrap(), "tv_standby");
        wake_frame(&mut power, &mut remote, mask, &route, 56_000);
        assert!(rx.try_recv().is_err());
        assert_eq!(
            remote.event(&msg(&[0x0f, REQUEST_ACTIVE_SOURCE], 56_010), mask),
            None
        );
        wake_frame(
            &mut power,
            &mut remote,
            mask,
            &[0x04, REPORT_POWER_STATUS, POWER_STANDBY],
            56_500,
        ); // Duplicate standby does not discard the fresh route.
        assert!(rx.try_recv().is_err());
        wake_frame(&mut power, &mut remote, mask, &on, 57_000);
        wake_frame(&mut power, &mut remote, mask, &path, 57_001);
        wake_frame(&mut power, &mut remote, mask, &route, 60_000);
        wake_frame(&mut power, &mut remote, mask, &path, 61_000);
        assert_eq!(rx.try_recv().unwrap(), "tv_on");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn standby_and_wake_survive_backpressure_but_require_fresh_same_bus_evidence() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut power = PowerEvents::new(tx);
        let adapter = TEST_ADAPTER;
        let other = AdapterId {
            device: 2,
            ..adapter
        };
        let route = Some(TEST_ROUTE);
        let selection = Selection::Route("TV Routing Change");

        power.select(adapter, selection);
        power.observe(adapter, route, POWER_ON);
        assert_eq!(power.finish(adapter, true), None);
        assert!(rx.try_recv().is_err());

        power.tx.try_send("up".into()).unwrap();
        power.observe(adapter, route, POWER_TO_STANDBY);
        power.select(adapter, selection);
        power.observe(adapter, route, POWER_STANDBY);
        power.invalidate(adapter); // HPD loss or a reopen of this CEC adapter.
        power.hotplug();
        power.hotplug();
        power.observe(other, route, POWER_ON);
        assert_eq!(power.finish(other, true), None);
        assert_eq!(power.finish(adapter, true), None);

        power.select(other, selection);
        power.observe(adapter, route, POWER_ON);
        assert_eq!(power.finish(adapter, true), None);
        // A report On from before another disconnect cannot wake on the new route.
        power.invalidate(adapter);
        power.select(adapter, selection);
        assert_eq!(power.finish(adapter, true), None);
        power.observe(adapter, route, POWER_ON);
        assert_eq!(power.finish(adapter, false), None);
        assert_eq!(power.finish(adapter, true), Some(selection));
        power.observe(adapter, route, POWER_STANDBY);
        for event in [
            "up",
            "tv_standby",
            "tv_hotplug",
            "tv_wait_input",
            "tv_on",
            "tv_standby",
        ] {
            power.flush();
            assert_eq!(rx.try_recv().unwrap(), event);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_wake_key_keeps_its_order_when_ordinary_keys_are_dropped() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut power = PowerEvents::new(tx);
        power.set_control(Some(TEST_ADAPTER));
        power.observe(TEST_ADAPTER, Some(TEST_ROUTE), POWER_STANDBY);
        power.observe(TEST_ADAPTER, Some(TEST_ROUTE), POWER_ON);

        let volume = msg(&[0x04, USER_CONTROL_PRESSED, 0x41], 10);
        assert!(!power.send_key(TEST_ADAPTER, &volume, "volume_up"));
        let pause = msg(&[0x04, USER_CONTROL_PRESSED, 0x46], 11);
        assert!(power.send_key(TEST_ADAPTER, &pause, "pause"));
        assert_eq!(power.finish(TEST_ADAPTER, true), Some(Selection::Remote));

        for expected in ["tv_ready", "tv_standby", "pause", "tv_on"] {
            power.flush();
            assert_eq!(rx.try_recv().unwrap(), expected);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn fresh_selection_during_logical_address_reclaim_survives_on_the_same_route() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let mut remote = Remote::default();
        remote
            .routing
            .update(Source::registered(TEST_ROUTE, 1 << 4));

        wake_frame(&mut power, &mut remote, 1 << 4, &[0x04, STANDBY], 1);
        wake_frame(
            &mut power,
            &mut remote,
            0,
            &[0x0f, SET_STREAM_PATH, 0x10, 0],
            2,
        );
        wake_frame(
            &mut power,
            &mut remote,
            0,
            &[0x0f, REPORT_POWER_STATUS, POWER_ON],
            3,
        );
        assert_eq!(rx.try_recv().unwrap(), "tv_standby");
        assert!(rx.try_recv().is_err());

        remote
            .routing
            .update(Source::registered(TEST_ROUTE, 1 << 8));
        // A directed command to the old LA cannot corroborate the new claim.
        assert_eq!(
            remote.event(&msg(&[0x04, USER_CONTROL_PRESSED, 0x44], 4), 1 << 8),
            None
        );
        assert_eq!(
            power.finish(TEST_ADAPTER, true),
            Some(Selection::Route("TV Set Stream Path"))
        );
        assert_eq!(rx.try_recv().unwrap(), "tv_on");
    }

    #[test]
    fn another_standby_while_waiting_for_input_starts_a_new_cycle() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let route = Some(TEST_ROUTE);
        let id = TEST_ADAPTER;
        for _ in 0..2 {
            power.observe(id, route, POWER_TO_STANDBY);
            power.observe(id, route, POWER_STANDBY);
            power.observe(id, route, POWER_TO_ON);
            assert_eq!(power.finish(id, true), None);
            assert_eq!(rx.try_recv().unwrap(), "tv_standby");
            assert!(rx.try_recv().is_err());
            for _ in 0..2 {
                power.observe(id, route, POWER_ON);
                assert_eq!(power.finish(id, true), None);
            }
            assert_eq!(rx.try_recv().unwrap(), "tv_wait_input");
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn only_pending_playback_can_request_input_and_request_is_not_proof() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let mut remote = Remote::default();
        let mask = 1 << 4;
        let source = Source::registered(TEST_ROUTE, mask).unwrap();
        remote.routing.update(Some(source));
        wake_frame(&mut power, &mut remote, mask, &[0x0f, STANDBY], 1);
        assert_eq!(power.input_request(TEST_ADAPTER, source, true), None);
        // Waking into the TV's tuner before On doesn't override the opt-in.
        wake_frame(
            &mut power,
            &mut remote,
            mask,
            &[0x0f, SET_STREAM_PATH, 0, 0],
            2,
        );
        wake_frame(
            &mut power,
            &mut remote,
            mask,
            &[0x04, REPORT_POWER_STATUS, POWER_ON],
            3,
        );
        assert_eq!(power.input_request(TEST_ADAPTER, source, false), None); // Paused/stopped manually.
        let alternate = Source::registered(0x2000, 1 << 8).unwrap();
        assert_eq!(power.input_request(TEST_ADAPTER, alternate, true), None);
        let request = power.input_request(TEST_ADAPTER, source, true).unwrap();
        let frame = &request.bytes[..request.len as usize];
        assert_eq!(frame, &[0x4f, ACTIVE_SOURCE, 0x10, 0x00]);
        assert_eq!(wake_frame(&mut power, &mut remote, mask, frame, 4), None);
        assert_eq!(
            remote.event(&msg(&[0x0f, REQUEST_ACTIVE_SOURCE], 5), mask),
            None
        );
        assert_eq!(power.input_request(TEST_ADAPTER, source, true), None);
        assert_eq!(rx.try_recv().unwrap(), "tv_standby");
        assert_eq!(rx.try_recv().unwrap(), "tv_wait_input");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn displaced_route_loses_wake_proof_and_prevents_reclaim_after_on() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let mut remote = Remote::default();
        let mask = 1 << 8;
        let source = Source::registered(TEST_ROUTE, mask).unwrap();
        remote.routing.update(Some(source));
        wake_frame(&mut power, &mut remote, mask, &[0x0f, STANDBY], 1);
        let pi = [0x0f, SET_STREAM_PATH, 0x10, 0];
        let alternate = [0x0f, SET_STREAM_PATH, 0x20, 0];
        let on = [0x08, REPORT_POWER_STATUS, POWER_ON];
        wake_frame(&mut power, &mut remote, mask, &pi, 2);
        wake_frame(
            &mut power,
            &mut remote,
            mask,
            &[0x4f, ACTIVE_SOURCE, 0x20, 0],
            3,
        );
        wake_frame(&mut power, &mut remote, mask, &on, 4);
        assert_eq!(rx.try_recv().unwrap(), "tv_standby");
        assert_eq!(rx.try_recv().unwrap(), "tv_wait_input");
        assert!(rx.try_recv().is_err());
        wake_frame(&mut power, &mut remote, mask, &alternate, 5);
        assert_eq!(power.input_request(TEST_ADAPTER, source, true), None);
        wake_frame(&mut power, &mut remote, mask, &pi, 6);
        assert_eq!(rx.try_recv().unwrap(), "tv_on");
    }

    #[test]
    fn a_forwarded_tv_transport_key_runs_before_wake_even_without_active_source() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut power = PowerEvents::new(tx);
        let mut remote = Remote::default();
        let mask = 1 << 11;
        remote.routing.update(Source::registered(TEST_ROUTE, mask));

        let on = [0x0b, REPORT_POWER_STATUS, POWER_ON];
        let volume = [0x0b, USER_CONTROL_PRESSED, 0x41];
        let avr_key = [0x5b, USER_CONTROL_PRESSED, 0x01];
        for (frame, key) in [
            ([0x0b, USER_CONTROL_PRESSED, 0x44], "play"),
            ([0x0b, USER_CONTROL_PRESSED, 0x46], "pause"),
        ] {
            wake_frame(&mut power, &mut remote, mask, &[0x0f, STANDBY], 1);
            wake_frame(&mut power, &mut remote, mask, &on, 2);
            wake_frame(&mut power, &mut remote, mask, &volume, 3);
            wake_frame(&mut power, &mut remote, mask, &avr_key, 4);
            assert_eq!(rx.try_recv().unwrap(), "tv_standby");
            assert_eq!(rx.try_recv().unwrap(), "tv_wait_input");
            assert!(rx.try_recv().is_err());

            assert_eq!(
                wake_frame(&mut power, &mut remote, mask, &frame, 5),
                Some(Selection::Remote)
            );
            wake_frame(&mut power, &mut remote, mask, &frame, 6);
            assert_eq!(rx.try_recv().unwrap(), key);
            assert_eq!(rx.try_recv().unwrap(), "tv_on");
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn a_power_query_requires_a_current_report_not_a_bus_ack() {
        let mask = 1 << 4;
        let now = Instant::now();
        let mut query = PowerQuery::default();
        query.started(7);
        let mut ack = Message::outgoing(4, TV, &[GIVE_DEVICE_POWER_STATUS]);
        ack.sequence = 7;
        ack.tx_status = STATUS_OK;
        assert!(matches!(
            query.reply(&ack, mask),
            Some(PowerReply::WaitingOrSuperseded)
        ));
        assert!(!query.due(now + POWER_QUERY_FAST));

        let mut report = msg(&[0x04, 0x90, POWER_ON], 0);
        report.sequence = 6;
        assert!(query.reply(&report, mask).is_none());
        query.observe(now, POWER_TO_STANDBY, false);
        report.sequence = 7;
        assert!(matches!(
            query.reply(&report, mask),
            Some(PowerReply::WaitingOrSuperseded)
        ));
        assert!(query.due(now + POWER_QUERY_FAST));

        query.started(8);
        let mut wrong_sender = msg(&[0x54, 0x90, POWER_ON], 0);
        wrong_sender.sequence = 8;
        assert!(matches!(
            query.reply(&wrong_sender, mask),
            Some(PowerReply::Failed)
        ));
        query.started(9);
        let mut broadcast = msg(&[0x0f, 0x90, POWER_TO_ON], 0);
        broadcast.sequence = 9;
        assert!(matches!(
            query.reply(&broadcast, mask),
            Some(PowerReply::Status(POWER_TO_ON))
        ));
    }

    #[test]
    fn standby_queries_stay_prompt_and_an_unresponsive_tv_backs_off() {
        let now = Instant::now();
        let just_before = Duration::from_millis(1);
        let mut query = PowerQuery::default();
        query.observe(now, POWER_ON, true);
        assert!(!query.due(now + POWER_QUERY_INACTIVE));
        query.inactive(now);
        assert!(!query.due(now + POWER_QUERY_INACTIVE - just_before));
        assert!(query.due(now + POWER_QUERY_INACTIVE));
        query.observe(now, POWER_STANDBY, false);
        assert!(!query.due(now + POWER_QUERY_FAST - just_before));
        assert!(query.due(now + POWER_QUERY_FAST));

        for _ in 0..5 {
            query.failed(now, false);
        }
        let wake_retry = POWER_QUERY_FAST * 2;
        assert!(!query.due(now + wake_retry));
        query.failed(now, true);
        assert!(!query.due(now + wake_retry - just_before));
        assert!(query.due(now + wake_retry));
        query.observe(now, POWER_TO_ON, false);
        assert!(query.due(now + POWER_QUERY_FAST));
    }

    #[test]
    fn directed_deck_commands_are_independent_requests() {
        let mut r = Remote::default();
        let mask = 1 << 11;
        for (opcode, operand, key) in [
            (0x41, 0x24, "play"),
            (0x41, 0x25, "pause"),
            (0x41, 0x05, "fast_forward"),
            (0x41, 0x0b, "rewind"),
            (0x42, 0x01, "next"),
            (0x42, 0x02, "previous"),
            (0x42, 0x03, "stop"),
        ] {
            let frame = [0x0b, opcode, operand];
            assert_eq!(r.event(&msg(&frame, 0), mask), Some(Action::Key(key)));
            assert_eq!(r.event(&msg(&frame, 80), mask), Some(Action::Key(key)));
        }
        for frame in [
            &[0x0b, 0x41, 0x20][..], // Reverse playback is not supported.
            &[0x0b, 0x42, 0x04],     // No ejectable media.
            &[0x0f, 0x42, 0x01],     // Deck commands must be directed.
            &[0x0b, 0x42, 0x01, 0],  // Unexpected operand.
            &[0x0b, 0x41],           // Missing play mode.
        ] {
            assert_eq!(r.event(&msg(frame, 160), mask), None, "{frame:?}");
        }
    }

    #[test]
    fn channel_keys_fire_once_until_release_even_on_a_long_hold() {
        let mut r = Remote::default();
        let mask = 1 << 4;
        for (code, key) in [(0x30, "channel_up"), (0x31, "channel_down")] {
            let press = [0x04, 0x44, code];
            let release = [0x04, 0x45];
            let start = u64::from(code - 0x30) * 2_000;
            assert_eq!(r.event(&msg(&press, start), mask), Some(Action::Key(key)));
            for offset in [100, 400, 800, 1_200] {
                assert_eq!(r.event(&msg(&press, start + offset), mask), None);
            }
            assert_eq!(r.event(&msg(&release, start + 1_250), mask), None);
            assert_eq!(
                r.event(&msg(&press, start + 1_300), mask),
                Some(Action::Key(key))
            );
            assert_eq!(r.event(&msg(&release, start + 1_400), mask), None);
        }
    }

    #[test]
    fn directional_hold_repeats_and_release_is_scoped_to_the_initiator() {
        let mut r = Remote::default();
        let mask = 1 << 4;
        let up = [0x04, 0x44, 0x01];
        assert_eq!(r.event(&msg(&up, 0), mask), Some(Action::Key("up")));
        assert_eq!(r.event(&msg(&up, 200), mask), None);
        assert_eq!(r.event(&msg(&up, 250), mask), Some(Action::Key("up")));
        assert_eq!(r.event(&msg(&up, 400), mask), Some(Action::Key("up")));
        assert_eq!(r.event(&msg(&up, 450), mask), None);
        assert_eq!(
            r.event(&msg(&[0x54, 0x44, 0x01], 475), mask),
            Some(Action::Key("up"))
        );
        assert_eq!(r.event(&msg(&[0x54, 0x45], 490), mask), None);
        assert_eq!(r.event(&msg(&up, 500), mask), None);
        assert_eq!(r.event(&msg(&[0x04, 0x45], 520), mask), None);
        assert_eq!(r.event(&msg(&up, 540), mask), Some(Action::Key("up")));
    }

    #[test]
    fn ucp_honors_play_modes_and_explicit_or_inferred_release() {
        let mut r = Remote::default();
        let mask = 1 << 4;
        let play = [0x04, 0x44, 0x60, 0x24];
        let still = [0x04, 0x44, 0x60, 0x25];
        let pause = [0x04, 0x44, 0x61];
        assert_eq!(r.event(&msg(&play, 0), mask), Some(Action::Key("play")));
        assert_eq!(r.event(&msg(&still, 100), mask), Some(Action::Key("pause")));
        assert_eq!(r.event(&msg(&still, 590), mask), None);
        assert_eq!(
            r.event(&msg(&still, 1140), mask),
            Some(Action::Key("pause"))
        );
        assert_eq!(r.event(&msg(&[0x04, 0x45], 1210), mask), None);
        assert_eq!(
            r.event(&msg(&still, 1300), mask),
            Some(Action::Key("pause"))
        );
        assert_eq!(
            r.event(&msg(&pause, 1400), mask),
            Some(Action::Key("pause"))
        );
        assert_eq!(r.event(&msg(&pause, 1850), mask), None);
        assert_eq!(
            r.event(&msg(&[0x04, 0x44, 0x60], 1900), mask),
            Some(Action::Key("play"))
        );
    }

    #[test]
    fn automatic_announcement_needs_a_registered_source_and_an_awake_tv() {
        let mut routing = Routing::default();
        let mask = 1 << 11;
        for (physical, mask) in [
            (0, mask),
            (0xffff, mask),
            (0x2010, mask),
            (0x2100, 0),
            (0x2100, 1 << 15),
            (0x2100, mask | (1 << 8)),
        ] {
            assert_eq!(Source::registered(physical, mask), None);
        }

        let source = Source::registered(0x2100, mask).unwrap();
        routing.update(Some(source));
        assert_eq!(routing.automatic(), None);
        routing.observe_power(POWER_TO_ON, false);
        assert_eq!(routing.automatic(), None);
        routing.observe_power(POWER_ON, false);
        assert!(matches!(
            routing.automatic(),
            Some(Announcement {
                enable_menu: true,
                ..
            })
        ));
        let announcement = source.announce();
        assert_eq!(
            &announcement.bytes[..announcement.len as usize],
            &[0xbf, 0x82, 0x21, 0x00]
        );
        routing.update(Some(source));
        assert_eq!(routing.automatic(), None); // Duplicate state event.
        routing.update(None);
        routing.update(Some(source));
        assert_eq!(routing.automatic(), None); // The old TV power reading is stale.
        routing.observe_power(POWER_ON, false);
        assert!(routing.automatic().is_some());
        routing.observe_power(POWER_STANDBY, true);
        routing.observe_power(POWER_ON, false);
        assert_eq!(routing.automatic(), None);
    }

    #[test]
    fn exact_tv_selection_works_without_a_power_reply_but_a_query_cannot_claim() {
        let mut remote = Remote::default();
        let mask = 1 << 11;
        remote.routing.update(Source::registered(0x2100, mask));
        for frame in [
            &[0x5f, 0x86, 0x21, 0x00][..], // Not from the TV.
            &[0x0b, 0x86, 0x21, 0x00],     // Set Stream Path is broadcast.
            &[0x0f, 0x86, 0x21],           // Truncated route.
            &[0x0f, 0x86, 0xff, 0xff],     // Invalid address.
            &[0x0f, 0x85],                 // A query does not select a source.
            &[0xff, 0x81, 0x21, 0x00],     // Unrelated switch announcement.
        ] {
            assert_eq!(remote.event(&msg(frame, 0), mask), None, "{frame:?}");
        }

        assert_eq!(
            remote.event(&msg(&[0x0f, 0x86, 0x21, 0x00], 0), mask),
            Some(Action::Selected("TV Set Stream Path"))
        );
        remote.routing.announce("TV Set Stream Path");
        assert!(matches!(
            remote.event(&msg(&[0x5f, 0x85], 0), mask),
            Some(Action::Announce(Announcement {
                enable_menu: false,
                ..
            }))
        ));

        let Some(Action::TvPower(power)) = remote.event(&msg(&[0x0f, 0x36], 0), mask) else {
            panic!("TV standby was not recognized");
        };
        remote.routing.observe_power(power, true);
        assert_eq!(remote.event(&msg(&[0x0f, 0x85], 0), mask), None);
        remote.routing.observe_power(POWER_ON, false);
        assert_eq!(remote.routing.automatic(), None); // A power cycle doesn't select the input.
        assert_eq!(
            remote.event(&msg(&[0x0f, 0x80, 0x00, 0x00, 0x21, 0x00], 0), mask),
            Some(Action::Selected("TV Routing Change"))
        );
    }

    #[test]
    fn switch_routing_requires_the_branch_the_tv_selected() {
        let mut remote = Remote::default();
        let mask = 1 << 4;
        remote.routing.update(Source::registered(0x2100, mask));
        assert_eq!(
            remote.event(&msg(&[0x0f, 0x86, 0x20, 0x00], 0), mask),
            Some(Action::Displaced)
        );
        remote.routing.observe_power(POWER_ON, false);
        assert_eq!(remote.routing.automatic(), None); // Parent path is not a selection.
        assert_eq!(remote.event(&msg(&[0xff, 0x81, 0x30, 0x00], 0), mask), None);
        assert_eq!(
            remote.event(&msg(&[0xff, 0x81, 0x21, 0x00], 0), mask),
            Some(Action::Selected("Routing Information selects LineUp"))
        );
        assert_eq!(
            remote.event(&msg(&[0x0f, 0x86, 0x20, 0x00], 0), mask),
            Some(Action::Displaced)
        );
        assert_eq!(
            remote.event(&msg(&[0xff, 0x81, 0x22, 0x00], 0), mask),
            Some(Action::Displaced)
        );
        assert_eq!(remote.event(&msg(&[0x0f, 0x85], 0), mask), None);
    }

    #[test]
    fn competing_source_is_not_reclaimed_by_queries_or_hpd_bounce() {
        let mut remote = Remote::default();
        let mask = 1 << 4;
        let source = Source::registered(0x1000, mask);
        remote.routing.update(source);
        remote.routing.observe_power(POWER_ON, false);
        assert!(remote.routing.automatic().is_some());
        assert_eq!(
            remote.event(&msg(&[0x8f, 0x82, 0x20, 0x00], 0), mask),
            Some(Action::Displaced)
        );
        assert_eq!(remote.event(&msg(&[0x0f, 0x85], 0), mask), None);

        remote.routing.update(None);
        remote.routing.update(source);
        remote.routing.observe_power(POWER_ON, false);
        assert_eq!(remote.routing.automatic(), None);
        assert_eq!(remote.event(&msg(&[0x0f, 0x85], 0), mask), None);
        assert_eq!(
            remote.event(&msg(&[0x0f, 0x86, 0x10, 0x00], 0), mask),
            Some(Action::Selected("TV Set Stream Path"))
        );
        remote.routing.announce("TV Set Stream Path");
        assert_eq!(
            remote.event(&msg(&[0x0f, 0x86, 0x00, 0x00], 0), mask),
            Some(Action::Displaced)
        ); // TV internal.
        assert_eq!(remote.event(&msg(&[0x5f, 0x85], 0), mask), None);
    }

    #[test]
    fn legacy_menu_and_power_queries_have_directed_replies() {
        let mut remote = Remote::default();
        let mask = 1 << 8;
        let mut check_reply = |request: &[u8], reply: &[u8]| {
            let Some(Action::Reply(message)) = remote.event(&msg(request, 0), mask) else {
                panic!("request {request:02x?} did not get a reply");
            };
            assert_eq!(&message.bytes[..message.len as usize], reply);
        };
        check_reply(&[0x08, 0x8f], &[0x80, 0x90, 0x00]); // LineUp is running.
        check_reply(&[0x08, 0x8d, 0x02], &[0x80, 0x8e, 0x01]); // Query inactive.
        check_reply(&[0x08, 0x8d, 0x00], &[0x80, 0x8e, 0x00]); // Activate.
        check_reply(&[0x08, 0x8d, 0x02], &[0x80, 0x8e, 0x00]); // Query active.
        check_reply(&[0x08, 0x8d, 0x01], &[0x80, 0x8e, 0x01]); // Deactivate.
        check_reply(&[0x08, 0x8d, 0x03], &[0x80, 0x00, 0x8d, 0x03]); // Invalid operand.
        assert_eq!(remote.event(&msg(&[0x0f, 0x8f], 0), mask), None);
        assert_eq!(remote.event(&msg(&[0x04, 0x8d, 0x02], 0), mask), None);
    }

    #[test]
    fn only_the_tv_can_signal_the_viera_capability_exchange() {
        let mut remote = Remote::default();
        let mask = 1 << 4;
        for variant in [0x03, 0x04, 0x05] {
            assert_eq!(
                remote.event(&msg(&[0x04, 0x89, 0x10, 0x01, variant], 0), mask),
                Some(Action::VieraCapabilitiesRequested)
            );
        }
        for frame in [
            &[0x54, 0x89, 0x10, 0x01, 0x04][..],         // Not the TV.
            &[0x5f, 0x87, 0x00, 0x80, 0x45],             // Vendor ID belongs to an AVR.
            &[0x0f, 0x89, 0x10, 0x01, 0x04],             // Not directed to LineUp.
            &[0x04, 0x89, 0x10, 0x02, 0x04],             // Not a capabilities request.
            &[0x04, 0xa0, 0x00, 0x80, 0x45, 0x06, 0x04], // No verified semantics.
            &[0x0f, 0xa0, 0x00, 0x80, 0x46, 0x20, 0x00], // Not Panasonic.
        ] {
            assert_eq!(remote.event(&msg(frame, 0), mask), None, "{frame:?}");
        }
        assert_eq!(
            remote.event(&msg(&[0x0f, 0x87, 0x00, 0x80, 0x45], 0), mask),
            Some(Action::TvVendor(PANASONIC))
        );
        assert_eq!(
            remote.event(&msg(&[0x0f, 0xa0, 0x00, 0x80, 0x45, 0x20, 0x01], 0), mask),
            Some(Action::TvPower(POWER_STANDBY))
        );
    }

    #[test]
    fn directed_volume_keys_control_lineup_but_mute_does_not_repeat() {
        let mut remote = Remote::default();
        let mask = 1 << 4;
        for (button, key) in [(0x41, "volume_up"), (0x42, "volume_down"), (0x43, "mute")] {
            let frame = [0x04, 0x44, button];
            assert_eq!(remote.event(&msg(&frame, 0), mask), Some(Action::Key(key)));
            assert_eq!(remote.event(&msg(&frame, 200), mask), None);
            assert_eq!(
                remote.event(&msg(&frame, 400), mask),
                (button != 0x43).then_some(Action::Key(key)),
            );
            assert_eq!(remote.event(&msg(&[0x04, 0x45], 450), mask), None);
        }
    }
}

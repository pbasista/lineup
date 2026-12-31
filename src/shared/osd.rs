//! OSD policy common to the ASS and Android Canvas renderers. The platform
//! supplies capabilities and content; neither the control order nor the focus
//! traversal depends on a renderer's drawing code.

use serde_json::{Value, json};

pub(crate) const CONTROL_TIMEOUT_MS: u64 = 8_000;

/// Transport geometry on the Android renderer's 960 × 540 design surface.
/// The Linux ASS canvas is 1280 × 720; round only at its pixel boundaries.
pub(crate) mod panel {
    pub const INSET: f32 = 30.0;
    pub const BOTTOM: f32 = 22.0;
    pub const RADIUS: f32 = 16.0;
    pub const ROW_TOP: f32 = 74.0;
    pub const FOOT: f32 = 16.0;
    // The title sits below the progress rail, independently of the lower
    // panel's single header line for media details, focus and time.
    pub const VIDEO_TITLE_TOP: f32 = 16.0;
    pub const VIDEO_TITLE_HEIGHT: f32 = 36.0;
    pub const VIDEO_TITLE_BASELINE: f32 = 25.0;
    pub const VIDEO_TITLE_SIZE: f32 = 20.0;
    pub const VIDEO_TITLE_RADIUS: f32 = 8.0;
    pub const VIDEO_ROW_TOP: f32 = 40.0;
    pub const VIDEO_FOOT: f32 = 10.0;
    pub const VIDEO_BASELINE: f32 = 26.0;
    pub const VIDEO_CLOCK_WIDTH: f32 = 132.0;
    pub const VIDEO_ACTION_WIDTH: f32 = 140.0;
    pub const ROW: f32 = 54.0;
    pub const CELL: f32 = 58.4;
    pub const DIAMETER: f32 = 44.0;
    pub const LABEL_WIDTH: f32 = 192.0;
    pub const PADDING: f32 = 12.0;
    pub const OPACITY: u8 = 224;

    #[cfg(not(target_os = "android"))]
    pub const fn linux(value: f32) -> u32 {
        (value * (4.0 / 3.0) + 0.5) as u32
    }
}

/// Only the on-screen transport wraps at playlist boundaries by default.
pub(crate) fn playback_command(op: &str, wrap: bool) -> Value {
    match op {
        // Saved remote mappings may still use the former track-only action.
        "previous_track" => json!({"op":"previous"}),
        "next" | "previous" if wrap => json!({"op":op,"_osd_wrap":true}),
        _ => json!({"op":op}),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "left" => Self::Left,
            "right" => Self::Right,
            "up" => Self::Up,
            "down" => Self::Down,
            _ => return None,
        })
    }

    pub(crate) fn horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    pub(crate) fn forward(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Control {
    Playlists,
    Previous,
    Rewind,
    Toggle,
    Forward,
    Next,
    Mode,
    AudioTrack,
    SubtitleTrack,
    Qr,
    Language,
    Power,
    VideoQuality,
}

impl Control {
    pub(crate) const TRANSPORT: [Self; 7] = [
        Self::Playlists,
        Self::Previous,
        Self::Rewind,
        Self::Toggle,
        Self::Forward,
        Self::Next,
        Self::Mode,
    ];

    pub(crate) fn transport(live: bool) -> impl DoubleEndedIterator<Item = Self> {
        Self::TRANSPORT
            .into_iter()
            .filter(move |control| !live || !matches!(control, Self::Rewind | Self::Forward))
    }
}

/// Traverse a row in display order, wrapping; if the selection disappeared,
/// start at the edge facing the movement. Works without copying the row.
pub(crate) fn step_row<T: PartialEq>(
    row: impl DoubleEndedIterator<Item = T>,
    current: T,
    forward: bool,
) -> Option<T> {
    fn next<T: PartialEq>(mut row: impl Iterator<Item = T>, current: T) -> Option<T> {
        let first = row.next()?;
        if first == current {
            Some(row.next().unwrap_or(first))
        } else {
            Some(
                row.skip_while(|item| *item != current)
                    .nth(1)
                    .unwrap_or(first),
            )
        }
    }
    if forward {
        next(row, current)
    } else {
        next(row.rev(), current)
    }
}

pub(crate) fn step_index(index: usize, count: usize, forward: bool) -> usize {
    if forward {
        (index + 1) % count
    } else {
        index.checked_sub(1).unwrap_or(count - 1)
    }
}

pub(crate) enum Scroll {
    /// Keep a fixed number of preceding rows, space permitting.
    Lead(usize),
    /// Leave visible rows stable until focus crosses an edge.
    KeepStart(usize),
}

/// Select visible rows from a longer list. The focus may also name a virtual
/// Back row after the real content.
pub(crate) fn list_window(
    count: usize,
    visible: usize,
    focus: usize,
    scroll: Scroll,
) -> std::ops::Range<usize> {
    let last = count.saturating_sub(visible);
    let focus = focus.min(count.saturating_sub(1));
    let start = match scroll {
        Scroll::KeepStart(start) => start
            .min(last)
            .min(focus)
            .max((focus + 1).saturating_sub(visible)),
        Scroll::Lead(lead) => focus.saturating_sub(lead).min(last),
    };
    start..(start + visible).min(count)
}

pub(crate) fn centered_start(width: f32, count: usize, cell: f32) -> f32 {
    (width - count as f32 * cell) / 2.0
}

pub(crate) fn progress_fraction(position: f64, duration: f64) -> f64 {
    (position / duration).clamp(0.0, 1.0)
}

pub(crate) type Color = [u8; 3];

pub(crate) struct Palette {
    pub(crate) background: Color,
    pub(crate) panel: Color,
    pub(crate) raised: Color,
    pub(crate) text: Color,
    pub(crate) muted: Color,
    pub(crate) accent: Color,
    pub(crate) accent_well: Color,
    pub(crate) outline: Color,
    pub(crate) rail: Color,
    pub(crate) marker_mute: Color,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Dark,
    Light,
}

impl Theme {
    pub(crate) fn palette(self) -> &'static Palette {
        match self {
            Self::Dark => &Palette {
                background: [11, 14, 19],
                panel: [22, 29, 39],
                raised: [32, 42, 55],
                text: [237, 242, 247],
                muted: [178, 191, 206],
                accent: [255, 129, 145],
                accent_well: [54, 33, 42],
                outline: [128, 145, 165],
                rail: [61, 74, 90],
                marker_mute: [88, 105, 126],
            },
            Self::Light => &Palette {
                background: [241, 244, 247],
                panel: [255, 255, 255],
                raised: [231, 236, 242],
                text: [24, 32, 44],
                muted: [78, 94, 112],
                accent: [179, 29, 53],
                accent_well: [252, 233, 237],
                outline: [104, 120, 139],
                rail: [205, 215, 225],
                marker_mute: [166, 177, 191],
            },
        }
    }

    pub(crate) fn marker(self, category: &str) -> Color {
        // Keep category colors and disabled blend in sync with web/style.css.
        let (light, dark) = match category {
            "sponsor" => ([0x00, 0x75, 0x53], [0x59, 0xe2, 0xa8]),
            "intro" => ([0x22, 0x62, 0xaa], [0x83, 0xba, 0xff]),
            "outro" => ([0x80, 0x3c, 0x9e], [0xd2, 0xa0, 0xf4]),
            "selfpromo" => ([0xb2, 0x2b, 0x58], [0xff, 0x91, 0xb3]),
            "interaction" => ([0x95, 0x61, 0x00], [0xf3, 0xcb, 0x68]),
            "filler" => ([0x56, 0x65, 0x76], [0xa5, 0xb2, 0xc5]),
            "preview" => ([0xaa, 0x47, 0x1c], [0xff, 0xa5, 0x78]),
            "music_offtopic" => ([0x00, 0x73, 0x80], [0x6c, 0xd9, 0xe5]),
            "hook" => ([0x68, 0x77, 0x04], [0xd2, 0xdf, 0x6f]),
            _ => return self.palette().muted,
        };
        if self == Self::Light { light } else { dark }
    }
}

pub(crate) fn blend(color: Color, base: Color) -> Color {
    std::array::from_fn(|i| ((55 * u16::from(color[i]) + 45 * u16::from(base[i]) + 50) / 100) as u8)
}

pub(crate) fn linux_controls(
    live: bool,
    audio: bool,
    tracks: (bool, bool),
    power: bool,
    quality: bool,
) -> impl DoubleEndedIterator<Item = Control> {
    Control::transport(live)
        .chain(tracks.0.then_some(Control::AudioTrack))
        .chain(tracks.1.then_some(Control::SubtitleTrack))
        .chain(audio.then_some(Control::Qr))
        .chain((quality && !audio && !live).then_some(Control::VideoQuality))
        .chain([Control::Language])
        .chain(power.then_some(Control::Power))
}

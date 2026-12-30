//! Playback timing independent of the renderer and network lookup.
use serde::Serialize;

pub(crate) const SPONSOR_CATEGORIES: [&str; 9] = [
    "sponsor",
    "intro",
    "outro",
    "selfpromo",
    "interaction",
    "filler",
    "preview",
    "music_offtopic",
    "hook",
];

pub(crate) fn category_bit(category: &str) -> u16 {
    SPONSOR_CATEGORIES
        .iter()
        .position(|&name| name == category)
        .map_or(0, |index| 1 << index)
}

/// Public timeline marker. Disabled segments remain visible.
#[derive(Serialize)]
pub(crate) struct SegmentMark {
    pub start: f64,
    pub end: f64,
    pub category: &'static str,
    pub skip: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) struct SkipRange {
    pub start: f64,
    pub end: f64,
}

impl SkipRange {
    pub fn contains(self, position: f64) -> bool {
        self.start <= position && position < self.end
    }

    pub fn clip(
        self,
        reported_duration: f64,
        duration: f64,
        units_per_second: f64,
    ) -> Option<Self> {
        (self.start < duration
            && self.end <= duration + units_per_second
            && (reported_duration == 0.
                || (reported_duration - duration).abs() <= units_per_second))
            .then(|| Self {
                end: self.end.min(duration),
                ..self
            })
    }

    pub fn join(&mut self, next: Self) -> bool {
        if next.start > self.end {
            return false;
        }
        self.end = self.end.max(next.end);
        true
    }
}

/// The renderer needs a real frame after the seek; leave the last 100 ms to EOS.
pub(crate) fn terminal(position: f64, duration: f64, units_per_second: f64) -> bool {
    duration - position <= units_per_second * 0.1
}

#[derive(Default)]
pub(crate) struct SkipPlay {
    pub undo: Option<f64>,
    pub suppressed: Option<f64>,
}

impl SkipPlay {
    pub fn manual_seek(&mut self, position: f64) {
        self.undo = None;
        self.suppressed = Some(position);
    }

    pub fn undo(&mut self) -> Option<f64> {
        let position = self.undo.take()?;
        self.suppressed = Some(position);
        Some(position)
    }

    pub fn remember_start(&mut self, position: f64, actual: f64) {
        if actual > position {
            self.undo = Some(position);
            // The first presented frame can round down inside the already skipped range.
            self.suppressed = Some(position);
        }
    }

    pub fn advance(
        &mut self,
        position: f64,
        units_per_second: f64,
        containing: impl Fn(f64) -> Option<SkipRange>,
    ) -> Option<f64> {
        if let Some(target) = self.suppressed {
            if let Some(range) = containing(target) {
                if range.contains(position) {
                    return None;
                }
            } else if position >= target - 0.35 * units_per_second
                && position < target + 0.75 * units_per_second
            {
                // A manual seek can precede the segment response or land just inside its range.
                if containing(position).is_some() {
                    self.suppressed = Some(position);
                }
                return None;
            }
            self.suppressed = None;
        }
        let range = containing(position)?;
        self.undo = Some(position);
        Some(range.end)
    }
}

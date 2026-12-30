use serde_json::Value;

use super::{Library, available, number};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advance {
    Next,
    RepeatOne,
    RepeatAll { reshuffle: bool },
    OsdWrap,
}

impl Advance {
    pub(crate) fn wraps(self) -> bool {
        matches!(self, Self::RepeatOne | Self::RepeatAll { .. })
    }

    pub(crate) fn reshuffles(self) -> bool {
        matches!(self, Self::RepeatAll { reshuffle: true })
    }

    pub(crate) fn restart(self, lib: &Library, eof: bool) -> bool {
        self.wraps()
            || (eof
                && lib
                    .active_playback()
                    .is_some_and(|p| p.repeat == "all" && p.repeats > 0))
    }

    pub(crate) fn restart_position(self, lib: &Library, item: &Value, eof: bool) -> Option<f64> {
        self.restart(lib, eof).then(|| number(item, "start"))
    }

    pub(crate) fn record(self, lib: &mut Library) -> bool {
        if self.wraps() {
            let playback = lib.active_playback_mut();
            playback.repeats = playback.repeats.saturating_add(1);
            true
        } else if self == Self::Next {
            lib.reset_repeat_one()
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepeatOne {
    PlayableStopAtLimit,
    SelectedFallThrough,
}

pub(crate) fn next_step(
    lib: &Library,
    current: Option<usize>,
    eof: bool,
    osd_wrap: bool,
    repeat_one: RepeatOne,
    // Linux proposes the pinned first entry at lookahead; Android shuffles
    // only when it applies a repeat, and cannot pre-plan that transition.
    wrapped_index: impl FnOnce(&[Value], Option<usize>, bool) -> Option<usize>,
) -> Option<(usize, Advance)> {
    let playback = lib.active_playback();
    let items = &lib.queue;
    if eof
        && let Some(index) = current
        && (repeat_one == RepeatOne::SelectedFallThrough || available(&items[index]))
        && let Some(playback) = playback.filter(|p| p.repeat == "one")
    {
        if playback.can_repeat() {
            return Some((index, Advance::RepeatOne));
        }
        if repeat_one == RepeatOne::PlayableStopAtLimit {
            return None;
        }
    }
    let after = current.map_or(0, |index| index + 1);
    if let Some(offset) = items[after..].iter().position(available) {
        return Some((after + offset, Advance::Next));
    }
    let earlier = &items[..after];
    if let Some(playback) = playback.filter(|p| p.repeat == "all" && p.can_repeat())
        && let Some(index) = wrapped_index(earlier, current, playback.reshuffle)
    {
        return Some((
            index,
            Advance::RepeatAll {
                reshuffle: playback.reshuffle,
            },
        ));
    }
    if osd_wrap {
        earlier
            .iter()
            .position(available)
            .map(|index| (index, Advance::OsdWrap))
    } else {
        None
    }
}

pub(crate) fn previous_index(lib: &Library, from: Option<usize>, wrap: bool) -> Option<usize> {
    let before = from?;
    let items = &lib.queue;
    items[..before].iter().rposition(available).or_else(|| {
        if wrap || lib.active_playback().is_some_and(|p| p.repeat == "all") {
            let after = before + 1;
            items[after..]
                .iter()
                .rposition(available)
                .map(|index| after + index)
        } else {
            None
        }
    })
}

pub(crate) fn replacement_index(items: &[Value], from: usize) -> Option<usize> {
    items[from..]
        .iter()
        .position(available)
        .map(|index| from + index)
        .or_else(|| items[..from].iter().rposition(available))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn repeat_one_limit_keeps_the_platforms_end_of_clip_policy() {
        let mut library = Library::new(Value::Null);
        library.queue = vec![
            json!({"key":"current"}),
            json!({"key":"unavailable","status":"private"}),
            json!({"key":"next","start":5.0,"resume":50.0}),
        ]
        .into();
        let playback = library.active_playback_mut();
        playback.repeat = "one".into();
        playback.repeat_limit = 1;
        playback.repeats = 1;

        let next = |policy| next_step(&library, Some(0), true, false, policy, |_, _, _| None);
        assert!(next(RepeatOne::PlayableStopAtLimit).is_none());
        let Some((2, Advance::Next)) = next(RepeatOne::SelectedFallThrough) else {
            panic!("Android should advance to the next playable clip after its repeat limit");
        };
        assert_eq!(
            Advance::Next.restart_position(&library, &library.queue[2], true),
            None
        );
    }
}

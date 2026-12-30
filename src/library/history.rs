use std::{
    collections::VecDeque,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{Library, Playback, key};

const MAX_STEPS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Before,
    After,
}

impl Side {
    pub(crate) fn restoring(self, added: bool) -> bool {
        (self == Self::After) == added
    }

    pub(crate) fn opposite(self) -> Self {
        match self {
            Self::Before => Self::After,
            Self::After => Self::Before,
        }
    }

    pub(crate) fn get<T>(self, pair: &(T, T)) -> &T {
        match self {
            Self::Before => &pair.0,
            Self::After => &pair.1,
        }
    }

    pub(crate) fn apply_play_count(self, item: &mut Value, removed: u64) {
        let count = item["plays"].as_u64().unwrap_or_default();
        item["plays"] = json!(match self {
            Self::Before => count.saturating_add(removed),
            Self::After => count.saturating_sub(removed),
        });
    }
}

#[derive(PartialEq)]
pub(crate) struct PlaybackOptions {
    repeat: String,
    repeat_limit: u64,
    reshuffle: bool,
    pub(crate) repeats: u64,
}

impl PlaybackOptions {
    pub(crate) fn read(library: &Library, key: &str) -> Self {
        let playback = library.playback.get(key);
        Self {
            repeat: playback.map_or_else(|| "off".into(), |p| p.repeat.clone()),
            repeat_limit: playback.map_or(0, |p| p.repeat_limit),
            reshuffle: playback.is_some_and(|p| p.reshuffle),
            repeats: playback.map_or(0, |p| p.repeats),
        }
    }

    pub(crate) fn restore(&self, playback: &mut Playback, from: Option<&Self>) {
        // Unrelated playback changes that happened since the edit survive replay.
        if from.is_none_or(|from| from.repeat != self.repeat) {
            playback.repeat.clone_from(&self.repeat);
        }
        if from.is_none_or(|from| from.repeat_limit != self.repeat_limit) {
            playback.repeat_limit = self.repeat_limit;
        }
        if from.is_none_or(|from| from.reshuffle != self.reshuffle) {
            playback.reshuffle = self.reshuffle;
        }
        if from.is_none_or(|from| from.repeats != self.repeats) {
            playback.repeats = self.repeats;
        }
    }
}

pub(crate) trait Entry {
    const BUDGET: [usize; 2];
    fn weight(&self) -> [usize; 2];
    fn summary(&self) -> Value;
}

pub(crate) struct Journal<A> {
    token: String,
    pub(crate) undo: VecDeque<A>,
    pub(crate) redo: VecDeque<A>,
}

impl<A> Default for Journal<A> {
    fn default() -> Self {
        Self {
            token: key(),
            undo: VecDeque::new(),
            redo: VecDeque::new(),
        }
    }
}

impl<A: Entry> Journal<A> {
    pub(crate) fn snapshot(&self) -> Value {
        let mut result = json!({"token":self.token});
        result["undo"] = self.undo.iter().rev().map(A::summary).collect();
        result["redo"] = self.redo.iter().rev().map(A::summary).collect();
        result
    }

    pub(crate) fn record(&mut self, action: A, change_id: &str) {
        self.redo.clear();
        // The first undo token also identifies the edit; replay rotates only the token.
        change_id.clone_into(&mut self.token);
        self.undo.push_back(action);
        self.trim();
    }

    pub(crate) fn invalidate(&mut self) {
        self.token = key();
    }

    pub(crate) fn validate(&self, command: &Value) -> Result<(Side, usize)> {
        ensure!(
            command["token"] == self.token,
            "History has changed. Refresh and try again."
        );
        let side = if command["op"] == "undo" {
            Side::Before
        } else {
            Side::After
        };
        let steps = if command["steps"].is_null() {
            1
        } else {
            command["steps"]
                .as_u64()
                .context("Invalid number of history steps")?
        };
        ensure!(
            steps > 0 && steps <= self.stack(side).len() as u64,
            "Not enough history steps"
        );
        Ok((side, steps as usize))
    }

    pub(crate) fn stack(&self, side: Side) -> &VecDeque<A> {
        match side {
            Side::Before => &self.undo,
            Side::After => &self.redo,
        }
    }

    fn stack_mut(&mut self, side: Side) -> &mut VecDeque<A> {
        match side {
            Side::Before => &mut self.undo,
            Side::After => &mut self.redo,
        }
    }

    pub(crate) fn pop(&mut self, side: Side) -> A {
        self.stack_mut(side)
            .pop_back()
            .expect("validated number of history steps")
    }

    pub(crate) fn finish_step(&mut self, action: A, side: Side) {
        self.stack_mut(side.opposite()).push_back(action);
    }

    pub(crate) fn trim(&mut self) {
        let [mut payload, mut keys] = self
            .undo
            .iter()
            .chain(&self.redo)
            .map(A::weight)
            .fold([0, 0], |[payload, keys], [p, k]| [payload + p, keys + k]);
        while self.undo.len() + self.redo.len() > MAX_STEPS
            || payload > A::BUDGET[0]
            || keys > A::BUDGET[1]
        {
            // Remove the distant end of a stack, never skip an intermediate action.
            let removed = if self.undo.len() >= self.redo.len() {
                self.undo.pop_front()
            } else {
                self.redo.pop_front()
            };
            let [p, k] = removed.expect("nonempty history").weight();
            payload -= p;
            keys -= k;
        }
    }
}

pub(crate) fn client_name(client: &str) -> &str {
    if client.is_empty() {
        "TV remote"
    } else {
        client
    }
}

pub(crate) fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn seek_label(label: &str, from: f64, to: f64) -> String {
    let clock = |position: f64| format!("{}:{:02}", position as u64 / 60, position as u64 % 60);
    format!("{label} · {} → {}", clock(from), clock(to))
}

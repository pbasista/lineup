use std::{collections::BTreeMap, sync::Arc};

pub(crate) const FREE_RESERVE: i64 = 64 * 1024 * 1024;
const GIB: i64 = 1 << 30;
const CHECK_INTERVAL_MS: i64 = 2_000;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Recency {
    touch: i64,
    key: Arc<str>,
    position: i64,
}

pub(super) struct Budget<S> {
    spans: BTreeMap<Recency, (i64, S)>,
    pub(super) resources: BTreeMap<Arc<str>, usize>,
    pins: BTreeMap<String, usize>,
    pub(super) generation: i64,
    pub(super) revision: i64,
    pub(super) free: i64,
    pub(super) limit: i64,
    checked_at: i64,
    percent: i64,
    gib: i64,
}

impl<S> Default for Budget<S> {
    fn default() -> Self {
        Self {
            spans: BTreeMap::new(),
            resources: BTreeMap::new(),
            pins: BTreeMap::new(),
            generation: 0,
            revision: 0,
            free: 0,
            limit: 0,
            checked_at: -CHECK_INTERVAL_MS,
            percent: 20,
            gib: 0,
        }
    }
}

impl<S> Budget<S> {
    pub(super) fn configure(&mut self, percent: i32, gib: i64) {
        self.percent = i64::from(percent.clamp(0, 100));
        self.gib = gib.clamp(0, 100_000);
    }

    pub(super) fn refresh(
        &mut self,
        now: i64,
        used: i64,
        force: bool,
        free: impl FnOnce() -> i64,
    ) -> bool {
        if !force && now - self.checked_at < CHECK_INTERVAL_MS {
            return false;
        }
        self.checked_at = now;
        self.free = free();
        let pool = self.free.saturating_add(used);
        let requested = if self.gib > 0 {
            self.gib * GIB
        } else {
            // Preserve the Android quota's rounding and floor, not the Linux cache's floor.
            pool / 100 * self.percent
        };
        let limit = requested.min(pool.saturating_sub(FREE_RESERVE)).max(0);
        if self.limit != limit {
            self.limit = limit;
            self.changed();
        }
        true
    }

    pub(super) fn changed(&mut self) {
        self.revision += 1;
    }

    pub(super) fn invalidate(&mut self) {
        self.generation += 1;
        self.changed();
        self.pins.clear();
    }

    pub(super) fn invalidate_over_limit(&mut self, used: i64) {
        // An explicitly reduced budget takes priority over an active export.
        if used > self.limit && self.has_pins() {
            self.invalidate();
        }
    }

    pub(super) fn forget_spans(&mut self) {
        self.spans.clear();
        self.resources.clear();
    }

    pub(super) fn has_pins(&self) -> bool {
        !self.pins.is_empty()
    }

    pub(super) fn pin(&mut self, primary: String, secondary: Option<String>) -> i64 {
        for key in std::iter::once(primary).chain(secondary) {
            *self.pins.entry(key).or_default() += 1;
        }
        self.generation
    }

    pub(super) fn unpin(&mut self, generation: i64, primary: &str, secondary: Option<&str>) {
        if generation != self.generation {
            return;
        }
        for key in std::iter::once(primary).chain(secondary) {
            if let Some(count) = self.pins.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    self.pins.remove(key);
                }
            }
        }
    }

    pub(super) fn add(&mut self, key: &str, position: i64, bytes: i64, touch: i64, span: S) {
        let key = self
            .resources
            .get_key_value(key)
            .map_or_else(|| Arc::from(key), |(key, _)| Arc::clone(key));
        let added = self
            .spans
            .insert(
                Recency {
                    key: Arc::clone(&key),
                    position,
                    touch,
                },
                (bytes, span),
            )
            .is_none();
        if added {
            *self.resources.entry(key).or_default() += 1;
            self.changed();
        }
    }

    pub(super) fn remove(&mut self, key: &str, position: i64, touch: i64) -> bool {
        let Some((key, _)) = self.resources.get_key_value(key) else {
            return false;
        };
        let key = Arc::clone(key);
        if self
            .spans
            .remove(&Recency {
                key: Arc::clone(&key),
                position,
                touch,
            })
            .is_none()
        {
            return false;
        }
        let count = self.resources.get_mut(&key).unwrap();
        *count -= 1;
        if *count == 0 {
            self.resources.remove(&key);
        }
        self.changed();
        true
    }

    pub(super) fn touch(&mut self, key: &str, position: i64, old_touch: i64, touch: i64, span: S) {
        let Some((key, _)) = self.resources.get_key_value(key) else {
            return;
        };
        let key = Arc::clone(key);
        if let Some((bytes, _)) = self.spans.remove(&Recency {
            key: Arc::clone(&key),
            position,
            touch: old_touch,
        }) {
            self.spans.insert(
                Recency {
                    key,
                    position,
                    touch,
                },
                (bytes, span),
            );
        }
    }

    pub(super) fn victims(&self, used: i64, reserve: i64) -> Vec<&S> {
        let mut victims = Vec::new();
        if !self.has_pins() && reserve <= self.limit {
            let mut used = used;
            for (bytes, span) in self.spans.values() {
                if used <= self.limit - reserve {
                    break;
                }
                victims.push(span);
                used -= *bytes;
            }
        }
        victims
    }

    pub(super) fn admit(
        &self,
        used: i64,
        bytes: i64,
        writing: bool,
        free: impl FnOnce() -> i64,
    ) -> bool {
        bytes <= self.limit
            && used <= self.limit - bytes
            && free() >= FREE_RESERVE + if writing { bytes } else { 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_admission_preserves_disk_floor_and_pending_write() {
        let mut budget = Budget::<()>::default();
        budget.configure(100, 0);
        assert!(budget.refresh(0, 0, false, || FREE_RESERVE - 1));
        assert_eq!(budget.limit, 0);
        assert!(!budget.refresh(1_999, 0, false, || panic!("disk stat was not due")));
        assert!(budget.refresh(2_000, 10, false, || FREE_RESERVE + 140));
        assert_eq!(budget.limit, 150);
        assert!(!budget.admit(140, 11, true, || panic!("quota cannot fit fragment")));
        assert!(!budget.admit(140, 10, true, || FREE_RESERVE + 9));
        assert!(budget.admit(140, 10, false, || FREE_RESERVE));
    }

    #[test]
    fn touch_reorders_eviction_without_dirtying_catalogue_and_pins_freeze_it() {
        let mut budget = Budget::default();
        budget.configure(100, 1);
        budget.refresh(0, 30, true, || FREE_RESERVE);
        budget.add("b", 0, 10, 0, 'b');
        budget.add("a", 10, 10, 0, 'c');
        budget.add("a", 0, 10, 0, 'a');
        assert_eq!(budget.victims(30, 20), vec![&'a', &'c']);
        let seen = budget.revision;
        budget.touch("a", 0, 0, 1, 'a');
        assert_eq!(budget.revision, seen);
        assert_eq!(budget.victims(30, 20), vec![&'c', &'b']);
        let lease = budget.pin("a".into(), Some("b".into()));
        assert!(budget.victims(30, 20).is_empty());
        budget.configure(0, 0);
        budget.refresh(1, 30, true, || FREE_RESERVE);
        budget.invalidate_over_limit(30);
        assert_ne!(budget.generation, lease);
        assert_eq!(budget.victims(30, 0), vec![&'c', &'b', &'a']);
        budget.pin("a".into(), None);
        budget.unpin(lease, "a", Some("b"));
        assert!(budget.victims(30, 0).is_empty());
    }
}

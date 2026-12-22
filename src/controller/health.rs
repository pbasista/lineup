use crate::hardware::cpu::{Reading, sample};
use serde::Serialize;
use std::time::Duration;

// Roughly one minute. Counts describe observations, not time spent throttled.
const WINDOW: usize = 15;

pub(super) fn readings(period: Duration) -> impl futures_util::Stream<Item = Reading> {
    async_stream::stream! {
        let mut clock = tokio::time::interval(period);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            clock.tick().await;
            yield tokio::task::spawn_blocking(sample).await.unwrap_or_default();
        }
    }
}

#[derive(Default, Serialize)]
pub(super) struct Cpu {
    #[serde(flatten)]
    latest: Reading,
    reduced: Option<bool>,
    recent: Counts,
    #[serde(skip)]
    history: [(Option<bool>, Option<bool>); WINDOW],
    #[serde(skip)]
    next: usize,
}

#[derive(Default, Serialize)]
struct Counts {
    samples: usize,
    measured: usize,
    reduced: usize,
    voltage: usize,
    undervoltage: usize,
}

impl Cpu {
    pub fn record(&mut self, reading: Reading) {
        self.latest = reading;
        // Compare with the contemporaneous OS reading, not the hardware
        // maximum: a governor may intentionally run a quiet CPU at half speed.
        self.reduced = reading
            .measured_mhz
            .zip(reading.reported_mhz)
            .map(|(measured, reported)| u64::from(measured) * 5 <= u64::from(reported) * 4);
        self.history[self.next] = (self.reduced, reading.undervoltage);
        self.next = (self.next + 1) % WINDOW;
        let mut counts = Counts {
            samples: (self.recent.samples + 1).min(WINDOW),
            ..Counts::default()
        };
        for &(reduced, low) in &self.history {
            if let Some(reduced) = reduced {
                counts.measured += 1;
                counts.reduced += usize::from(reduced);
            }
            if let Some(low) = low {
                counts.voltage += 1;
                counts.undervoltage += usize::from(low);
            }
        }
        self.recent = counts;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_readings_never_count_as_normal_or_reduced() {
        let mut cpu = Cpu::default();
        let idle = Reading {
            reported_mhz: Some(600),
            measured_mhz: Some(600),
            max_mhz: Some(1200),
            ..Reading::default()
        };
        cpu.record(idle);
        assert_eq!(cpu.reduced, Some(false));
        cpu.record(Reading {
            measured_mhz: Some(480),
            undervoltage: Some(false),
            ..idle
        });
        assert_eq!(cpu.reduced, Some(true));
        cpu.record(Reading {
            measured_mhz: None,
            undervoltage: Some(true),
            ..idle
        });
        cpu.record(Reading {
            reported_mhz: None,
            ..idle
        });
        let value = serde_json::to_value(cpu).unwrap();
        assert!(value["reduced"].is_null());
        assert_eq!(
            value["recent"],
            serde_json::json!({"samples":4,"measured":2,"reduced":1,"voltage":2,"undervoltage":1})
        );
    }

    #[test]
    fn recovered_power_does_not_keep_stale_warnings() {
        let mut cpu = Cpu::default();
        cpu.record(Reading {
            reported_mhz: Some(1200),
            measured_mhz: Some(600),
            undervoltage: Some(true),
            ..Reading::default()
        });
        for _ in 0..WINDOW {
            cpu.record(Reading {
                undervoltage: Some(false),
                ..Reading::default()
            });
        }
        assert_eq!(cpu.recent.samples, WINDOW);
        assert_eq!(cpu.recent.voltage, WINDOW);
        assert_eq!(cpu.recent.undervoltage, 0);
        assert_eq!(cpu.recent.measured, 0);
        assert_eq!(cpu.recent.reduced, 0);
    }
}

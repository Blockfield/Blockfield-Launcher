//! Steady transfer figures: a sliding average speed and labels that stay long enough to read.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How often the figures on screen may change.
pub const REFRESH: Duration = Duration::from_millis(250);
const LABEL_HOLD: Duration = Duration::from_secs(1);
const SPEED_WINDOW: Duration = Duration::from_secs(4);
const SPEED_WARM_UP: Duration = Duration::from_millis(750);
const SAMPLE_SPACING: Duration = Duration::from_millis(100);

/// Shows the latest offered value, but never replaces one sooner than a second.
pub struct Held<T> {
    shown: Option<T>,
    pending: Option<T>,
    since: Option<Instant>,
}

impl<T> Default for Held<T> {
    fn default() -> Self {
        Self {
            shown: None,
            pending: None,
            since: None,
        }
    }
}

impl<T: PartialEq> Held<T> {
    pub fn offer(&mut self, value: T) {
        self.pending = (self.shown.as_ref() != Some(&value)).then_some(value);
    }

    pub fn current(&mut self, now: Instant) -> Option<&T> {
        let may_change = self
            .since
            .is_none_or(|since| now.saturating_duration_since(since) >= LABEL_HOLD);
        if may_change && self.pending.is_some() {
            self.shown = self.pending.take();
            self.since = Some(now);
        }
        self.shown.as_ref()
    }
}

/// Average speed over the last few seconds of a growing byte counter.
#[derive(Default)]
struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
    latest: u64,
}

impl SpeedMeter {
    fn record(&mut self, bytes: u64, now: Instant) {
        if bytes < self.latest {
            self.samples.clear();
        }
        self.latest = bytes;
        let spaced = self
            .samples
            .back()
            .is_none_or(|(time, _)| now.saturating_duration_since(*time) >= SAMPLE_SPACING);
        if spaced {
            self.samples.push_back((now, bytes));
        }
        while self
            .samples
            .get(1)
            .is_some_and(|(time, _)| now.saturating_duration_since(*time) >= SPEED_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    fn bytes_per_sec(&mut self, now: Instant) -> Option<f64> {
        self.record(self.latest, now);
        let (start, bytes) = *self.samples.front()?;
        let elapsed = now.saturating_duration_since(start);
        (elapsed >= SPEED_WARM_UP).then(|| (self.latest - bytes) as f64 / elapsed.as_secs_f64())
    }
}

/// File being transferred and the source serving it.
#[derive(Clone, PartialEq)]
pub struct TransferLabel {
    pub file: String,
    pub source: Option<String>,
}

/// Raw state of the running transfer between two screen refreshes.
#[derive(Default)]
pub struct Transfer {
    pub downloaded: u64,
    pub total: u64,
    pub total_known: bool,
    pub active: bool,
    pub label: Held<TransferLabel>,
    speed: SpeedMeter,
    refreshed: Option<Instant>,
}

impl Transfer {
    pub fn record(
        &mut self,
        downloaded: u64,
        total: u64,
        total_known: bool,
        network_bytes: u64,
        now: Instant,
    ) {
        self.downloaded = downloaded;
        self.total = total.max(downloaded);
        self.total_known = total_known && total > 0;
        self.active = true;
        self.speed.record(network_bytes, now);
    }

    pub fn has_bytes(&self) -> bool {
        self.downloaded > 0 || self.total > 0
    }

    pub fn finished(&self) -> bool {
        self.total_known && self.downloaded >= self.total
    }

    pub fn remaining(&self) -> Option<u64> {
        self.total_known.then(|| self.total - self.downloaded)
    }

    pub fn bytes_per_sec(&mut self, now: Instant) -> Option<f64> {
        if !self.active || self.finished() {
            return None;
        }
        self.speed.bytes_per_sec(now)
    }

    /// True at most once per [`REFRESH`], or right away when `force` is set.
    pub fn take_refresh(&mut self, now: Instant, force: bool) -> bool {
        let due = force
            || self
                .refreshed
                .is_none_or(|last| now.saturating_duration_since(last) >= REFRESH);
        if due {
            self.refreshed = Some(now);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn label_stays_a_second_and_then_shows_the_latest() {
        let start = Instant::now();
        let mut label = Held::default();
        label.offer("a");
        assert_eq!(label.current(start), Some(&"a"));
        label.offer("b");
        label.offer("c");
        assert_eq!(label.current(after(start, 900)), Some(&"a"));
        assert_eq!(label.current(after(start, 1000)), Some(&"c"));
        assert_eq!(label.current(after(start, 5000)), Some(&"c"));
    }

    #[test]
    fn speed_averages_bursts_and_fades_to_zero_on_a_stall() {
        let start = Instant::now();
        let mut transfer = Transfer::default();
        for step in 0..=80 {
            let burst = (step / 10) * MIB;
            transfer.record(burst, 100 * MIB, true, burst, after(start, step * 100));
        }
        let speed = transfer.bytes_per_sec(after(start, 8000)).unwrap();
        assert!((speed / MIB as f64 - 1.0).abs() < 0.3, "{speed}");
        let fading = transfer.bytes_per_sec(after(start, 10_000)).unwrap();
        assert!(fading > 0.0 && fading < speed);
        assert_eq!(transfer.bytes_per_sec(after(start, 12_500)), Some(0.0));
    }

    #[test]
    fn speed_ignores_resumed_bytes_and_restarts_with_the_counter() {
        let start = Instant::now();
        let mut transfer = Transfer::default();
        transfer.record(200 * MIB, 300 * MIB, true, 0, start);
        assert_eq!(transfer.bytes_per_sec(after(start, 100)), None);
        transfer.record(202 * MIB, 300 * MIB, true, 2 * MIB, after(start, 1000));
        assert_eq!(
            transfer.bytes_per_sec(after(start, 1000)),
            Some(2.0 * MIB as f64)
        );
        transfer.record(0, 300 * MIB, true, 0, after(start, 1100));
        assert_eq!(transfer.bytes_per_sec(after(start, 1200)), None);
    }

    #[test]
    fn remaining_needs_a_known_total() {
        let start = Instant::now();
        let mut transfer = Transfer::default();
        transfer.record(3, 10, false, 3, start);
        assert_eq!(transfer.remaining(), None);
        transfer.record(3, 10, true, 3, start);
        assert_eq!(transfer.remaining(), Some(7));
    }
}

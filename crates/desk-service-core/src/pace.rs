//! # Transfer pacing
//!
//! ## Responsibility
//! Keeps a file transfer behind picture and input: it goes as fast as it can while the data
//! queued on the way to a watching panel stays short, and backs off when it stays long. A
//! single late reading is ordinary jitter and only holds the rate. A busy picture still leaves
//! the transfer a small share, so it does not crawl.
//!
//! ## Scope Boundaries
//! - Pure arithmetic over injected instants and link readings; the callers sleep.
//! - Without a watching panel that echoes probes nothing is limited.
//!
//! ## Dependencies
//! The link reading of [`crate::link_rate`].

use crate::link_rate::Load;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Queue above this slows the transfer; below the video estimator's own limits, so the
/// transfer yields before the picture is cut.
const HIGH_QUEUE: Duration = Duration::from_millis(30);
/// Queue below this lets it speed up.
const LOW_QUEUE: Duration = Duration::from_millis(15);
/// Bytes per second a transfer starts with and never drops below.
const START: f64 = 128_000.0;
const FLOOR: f64 = 48_000.0;
const CEILING: f64 = 200_000_000.0;
/// The share kept beside a busy picture, as a part of what the picture itself gets.
const BESIDE_VIDEO: f64 = 0.25;
const ADJUST_EVERY: Duration = Duration::from_millis(100);
/// Time a cut needs to show in the readings before the next one.
const CUT_SPACING: Duration = Duration::from_millis(500);
/// Window of the measured rate.
const MEASURE: Duration = Duration::from_secs(1);

pub(crate) struct Pacer {
    /// Allowed bytes per second.
    rate: f64,
    slow_start: bool,
    /// When the bytes let through so far are used up.
    free_at: Option<Instant>,
    adjusted: Option<Instant>,
    cut: Option<Instant>,
    /// Since when every reading has been above [`HIGH_QUEUE`].
    high_since: Option<Instant>,
    sent: VecDeque<(Instant, usize)>,
}

impl Default for Pacer {
    fn default() -> Self {
        Self {
            rate: START,
            slow_start: true,
            free_at: None,
            adjusted: None,
            cut: None,
            high_since: None,
            sent: VecDeque::new(),
        }
    }
}

impl Pacer {
    /// How long to wait after moving `bytes`, given the link to the watching panel
    /// (`None`: nobody to disturb).
    pub(crate) fn delay(&mut self, now: Instant, load: Option<Load>, bytes: usize) -> Duration {
        let Some(load) = load else {
            self.free_at = None;
            return Duration::ZERO;
        };
        self.sent.push_back((now, bytes));
        while self
            .sent
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > MEASURE)
        {
            self.sent.pop_front();
        }
        self.adjust(now, load);
        let start = self.free_at.map_or(now, |free| free.max(now));
        let free = start + Duration::from_secs_f64(bytes as f64 / self.rate);
        self.free_at = Some(free);
        free.saturating_duration_since(now)
    }

    fn adjust(&mut self, now: Instant, load: Load) {
        let queue = load.queue;
        let floor = FLOOR.max(load.video_bytes_per_sec * BESIDE_VIDEO);
        self.rate = self.rate.max(floor);
        let recent = |at: Option<Instant>, within| {
            at.is_some_and(|t| now.saturating_duration_since(t) < within)
        };
        if recent(self.adjusted, ADJUST_EVERY) {
            return;
        }
        self.adjusted = Some(now);
        if queue > HIGH_QUEUE {
            let since = *self.high_since.get_or_insert(now);
            let standing = now.saturating_duration_since(since) >= ADJUST_EVERY;
            if standing && !recent(self.cut, CUT_SPACING) {
                self.cut = Some(now);
                self.slow_start = false;
                self.rate = (self.measured().min(self.rate) * 0.7).max(floor);
            }
            return;
        }
        self.high_since = None;
        if queue < LOW_QUEUE && !recent(self.cut, CUT_SPACING) {
            let step = if self.slow_start { 1.4 } else { 1.08 };
            // Only a rate that is being used proves there is room for more.
            if self.measured() > self.rate * 0.5 {
                self.rate = (self.rate * step).min(CEILING);
            }
        }
    }

    /// Bytes per second actually moved lately.
    fn measured(&self) -> f64 {
        let span = match (self.sent.front(), self.sent.back()) {
            (Some(first), Some(last)) => last.0.saturating_duration_since(first.0),
            _ => return self.rate,
        };
        if span < ADJUST_EVERY {
            return self.rate;
        }
        let bytes: usize = self.sent.iter().skip(1).map(|(_, n)| n).sum();
        bytes as f64 / span.as_secs_f64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a transfer of 32 KiB chunks for `secs` against a fixed queue reading and returns
    /// the bytes per second of the last second.
    fn run(pacer: &mut Pacer, now: &mut Instant, queue_ms: u64, video: f64, secs: u64) -> f64 {
        let load = Some(Load {
            queue: Duration::from_millis(queue_ms),
            video_bytes_per_sec: video,
        });
        let (end, mut last) = (*now + Duration::from_secs(secs), 0usize);
        while *now < end {
            let wait = pacer.delay(*now, load, 32 * 1024);
            *now += wait.max(Duration::from_micros(200));
            if end.saturating_duration_since(*now) < Duration::from_secs(1) {
                last += 32 * 1024;
            }
        }
        last as f64
    }

    #[test]
    fn speeds_up_on_a_clear_line_and_backs_off_when_the_queue_grows() {
        let (mut pacer, mut now) = (Pacer::default(), Instant::now());
        let clear = run(&mut pacer, &mut now, 0, 0.0, 5);
        assert!(clear > 1_000_000.0, "{clear}");
        let queued = run(&mut pacer, &mut now, 100, 0.0, 10);
        assert!(queued < clear / 10.0, "{queued}");
        assert!(queued >= FLOOR / 2.0, "it still moves: {queued}");
        let beside = run(&mut pacer, &mut now, 100, 1_000_000.0, 10);
        assert!(beside > 200_000.0 && beside < 300_000.0, "{beside}");
        let again = run(&mut pacer, &mut now, 0, 0.0, 30);
        assert!(again > queued * 10.0, "{again}");
    }

    #[test]
    fn a_lone_late_reading_does_not_slow_it() {
        let (mut pacer, mut now) = (Pacer::default(), Instant::now());
        run(&mut pacer, &mut now, 0, 0.0, 5);
        let mut last = 0.0;
        for _ in 0..10 {
            last = run(&mut pacer, &mut now, 0, 0.0, 1);
            now += ADJUST_EVERY;
            let spike = Some(Load {
                queue: Duration::from_millis(120),
                video_bytes_per_sec: 0.0,
            });
            now += pacer.delay(now, spike, 32 * 1024).max(ADJUST_EVERY);
        }
        assert!(last > 10_000_000.0, "{last}");
    }

    #[test]
    fn nobody_watching_means_no_limit() {
        let mut pacer = Pacer::default();
        assert_eq!(pacer.delay(Instant::now(), None, 1 << 20), Duration::ZERO);
    }
}

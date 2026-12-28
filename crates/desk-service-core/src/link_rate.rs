//! # Link estimator for adaptive video quality
//!
//! ## Responsibility
//! Turns "a probe was sent behind a video frame" and "the viewer echoed it" into the rate the
//! encoder should use: a bitrate cap, a frame-rate cap and a short *hold* while data is piling
//! up on the way. The probe is the existing `Ping`, the echo the existing `Pong`, so the
//! measured delay includes everything queued in front of it: this service, TCP and the network.
//!
//! ## Scope Boundaries
//! - Pure arithmetic over injected instants; no sockets, threads or clocks.
//! - A viewer that never echoes (older panel) is never limited.
//!
//! ## Dependencies
//! None.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Standing queue above this means the link is slower than the stream.
const CONGESTED_QUEUE: Duration = Duration::from_millis(120);
/// Standing queue below this means there is room to try more.
const CLEAR_QUEUE: Duration = Duration::from_millis(50);
/// Unanswered data older than the base delay plus this stops new frames from being produced.
const HOLD_QUEUE: Duration = Duration::from_millis(200);
/// Unanswered data older than the base delay plus this is congestion even without echoes.
const STALL_QUEUE: Duration = Duration::from_millis(600);
/// The queue is judged by its smallest value in this window, so one large frame is no alarm.
const QUEUE_WINDOW: Duration = Duration::from_millis(400);
/// Unconfirmed bytes that stop new frames at once, before any delay has had time to show;
/// room for one large keyframe, more on a link that proved to be fast.
const MIN_IN_FLIGHT: u64 = 200_000;
/// Window of the delivery-rate measurement.
const DELIVERY_WINDOW: Duration = Duration::from_millis(1000);
/// The base (empty link) delay is the smallest delay of the last one to two buckets.
const BASE_BUCKET: Duration = Duration::from_secs(15);
const CUT_SPACING: Duration = Duration::from_millis(1000);
const RAISE_SPACING: Duration = Duration::from_millis(1000);
/// No raise this soon after a cut, so the rate does not swing.
const RAISE_AFTER_CUT: Duration = Duration::from_secs(3);
/// How long the rate that last congested the link is approached carefully.
const CEILING_MEMORY: Duration = Duration::from_secs(15);

const MIN_BITRATE: f64 = 200_000.0;
/// At this cap the limit is meaningless and is removed.
const MAX_BITRATE: f64 = 50_000_000.0;
/// Frame-rate steps: below `.0` bit/s use `.1` frames per second (lowest first).
const FPS_STEPS: [(f64, u32); 3] = [(500_000.0, 10), (1_000_000.0, 15), (2_000_000.0, 20)];
/// Going back to a higher frame rate needs this much headroom over the step.
const FPS_HYSTERESIS: f64 = 1.25;

/// What the encoder should do. `0` means "no cap".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rate {
    pub bitrate_bps: u32,
    pub fps: u32,
    pub hold: bool,
}

impl Rate {
    /// The stricter of two limits (several viewers share one encoder).
    #[must_use]
    pub fn strictest(self, other: Self) -> Self {
        let cap = |a: u32, b: u32| match (a, b) {
            (0, x) | (x, 0) => x,
            (a, b) => a.min(b),
        };
        Self {
            bitrate_bps: cap(self.bitrate_bps, other.bitrate_bps),
            fps: cap(self.fps, other.fps),
            hold: self.hold || other.hold,
        }
    }
}

/// What a transfer has to share the link with.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Load {
    /// How long data waits on the way to the viewer, beyond the empty link.
    pub queue: Duration,
    pub video_bytes_per_sec: f64,
}

struct Probe {
    id: u64,
    sent: Instant,
    /// Video bytes sent on this link up to and including the probed frame.
    total: u64,
}

/// Per-viewer link state.
#[derive(Default)]
pub struct LinkEstimator {
    next_id: u64,
    total: u64,
    /// Bytes the viewer is known to have received.
    confirmed: u64,
    unanswered: VecDeque<Probe>,
    /// Echo arrivals with the bytes they confirm, newest last.
    delivered: VecDeque<(Instant, u64)>,
    delays: VecDeque<(Instant, Duration)>,
    base_now: Option<(Instant, Duration)>,
    base_before: Option<Duration>,
    cap: Option<f64>,
    fps: u32,
    ceiling: Option<(f64, Instant)>,
    last_cut: Option<Instant>,
    last_raise: Option<Instant>,
}

impl LinkEstimator {
    /// Records a video frame of `bytes` just before it is written; returns the probe id that
    /// follows it on the wire.
    pub fn on_sent(&mut self, now: Instant, bytes: usize) -> u64 {
        self.next_id += 1;
        self.total += bytes as u64;
        self.unanswered.push_back(Probe {
            id: self.next_id,
            sent: now,
            total: self.total,
        });
        self.next_id
    }

    /// The viewer echoed probe `id`: everything sent up to it has arrived.
    pub fn on_echo(&mut self, now: Instant, id: u64) {
        let mut hit = None;
        while self.unanswered.front().is_some_and(|p| p.id <= id) {
            hit = self.unanswered.pop_front();
        }
        let Some(probe) = hit.filter(|p| p.id == id) else {
            return;
        };
        self.confirmed = probe.total;
        let delay = now.saturating_duration_since(probe.sent);
        match self.base_now {
            Some((since, low)) if now.saturating_duration_since(since) < BASE_BUCKET => {
                self.base_now = Some((since, low.min(delay)));
            }
            previous => {
                self.base_before = previous.map(|(_, low)| low);
                self.base_now = Some((now, delay));
            }
        }
        self.delays.push_back((now, delay));
        self.delivered.push_back((now, probe.total));
        self.trim(now);
    }

    /// Forgets data in flight (the viewer paused and joined again); the learnt rate stays.
    pub fn restart(&mut self) {
        self.unanswered.clear();
        self.confirmed = self.total;
        self.delivered.clear();
        self.delays.clear();
    }

    fn trim(&mut self, now: Instant) {
        // The last delay is kept so a quiet screen still has a queue reading.
        while self.delays.len() > 1
            && now.saturating_duration_since(self.delays[0].0) > QUEUE_WINDOW
        {
            self.delays.pop_front();
        }
        while self.delivered.len() > 2
            && now.saturating_duration_since(self.delivered[1].0) >= DELIVERY_WINDOW
        {
            self.delivered.pop_front();
        }
    }

    /// What the link to the viewer carries now; `None` for a viewer that never echoed.
    pub fn load(&self, now: Instant) -> Option<Load> {
        let base = self.base()?;
        let over = |d: Duration| d.saturating_sub(base);
        let standing = self.delays.iter().map(|(_, d)| over(*d)).min();
        let waiting = self
            .unanswered
            .front()
            .map(|p| over(now.saturating_duration_since(p.sent)));
        Some(Load {
            queue: standing
                .unwrap_or_default()
                .max(waiting.unwrap_or_default()),
            video_bytes_per_sec: self.delivery_bps().unwrap_or_default() / 8.0,
        })
    }

    fn base(&self) -> Option<Duration> {
        let (_, low) = self.base_now?;
        Some(self.base_before.map_or(low, |before| before.min(low)))
    }

    /// Bits per second the link delivered over the last window.
    fn delivery_bps(&self) -> Option<f64> {
        let (first, last) = (self.delivered.front()?, self.delivered.back()?);
        let secs = last.0.saturating_duration_since(first.0).as_secs_f64();
        (secs >= 0.2).then(|| (last.1 - first.1) as f64 * 8.0 / secs)
    }

    /// Evaluates the link now and returns the limit for the encoder.
    pub fn rate(&mut self, now: Instant) -> Rate {
        let Some(base) = self.base() else {
            return Rate::default();
        };
        let waiting = self.unanswered.front().map_or(Duration::ZERO, |p| {
            now.saturating_duration_since(p.sent).saturating_sub(base)
        });
        let standing = self
            .delays
            .iter()
            .map(|(_, d)| d.saturating_sub(base))
            .min()
            .unwrap_or_default();
        let spread = self.delays.len() > 1;
        if (spread && standing > CONGESTED_QUEUE) || waiting > STALL_QUEUE {
            self.cut(now);
        } else if standing < CLEAR_QUEUE && waiting < CONGESTED_QUEUE {
            self.raise(now);
        }
        self.fps = fps_for(self.cap, self.fps);
        let allowed = self
            .delivery_bps()
            .map_or(0, |bps| (bps * HOLD_QUEUE.as_secs_f64() * 2.0 / 8.0) as u64)
            .max(MIN_IN_FLIGHT);
        Rate {
            bitrate_bps: self.cap.map_or(0, |c| c as u32),
            fps: self.fps,
            hold: waiting > HOLD_QUEUE || self.total - self.confirmed > allowed,
        }
    }

    fn cut(&mut self, now: Instant) {
        if recently(self.last_cut, now, CUT_SPACING) {
            return;
        }
        self.last_cut = Some(now);
        let current = self.cap.unwrap_or(MAX_BITRATE);
        let next = match self.delivery_bps() {
            Some(measured) => {
                self.ceiling = Some((measured, now));
                (measured * 0.8).min(current)
            }
            // Nothing is coming back at all: halve, starting from a moderate rate.
            None => current.min(4_000_000.0) * 0.5,
        };
        self.cap = Some(next.max(MIN_BITRATE));
    }

    fn raise(&mut self, now: Instant) {
        let Some(cap) = self.cap else {
            return;
        };
        if recently(self.last_cut, now, RAISE_AFTER_CUT)
            || recently(self.last_raise, now, RAISE_SPACING)
        {
            return;
        }
        // A quiet screen proves nothing about the link: only raise a cap that is being used.
        if self.delivery_bps().is_some_and(|d| d < cap * 0.4) {
            return;
        }
        self.last_raise = Some(now);
        let near_ceiling = self.ceiling.is_some_and(|(c, at)| {
            now.saturating_duration_since(at) < CEILING_MEMORY && cap >= c * 0.75
        });
        let next = cap * if near_ceiling { 1.05 } else { 1.25 };
        self.cap = (next < MAX_BITRATE).then_some(next);
    }
}

fn recently(at: Option<Instant>, now: Instant, within: Duration) -> bool {
    at.is_some_and(|t| now.saturating_duration_since(t) < within)
}

/// Frame-rate cap for a bitrate cap, with headroom required before going back up.
fn fps_for(cap: Option<f64>, current: u32) -> u32 {
    let Some(cap) = cap else {
        return 0;
    };
    let pick = |scale: f64| {
        FPS_STEPS
            .iter()
            .find(|(below, _)| cap < below * scale)
            .map_or(0, |&(_, fps)| fps)
    };
    let down = pick(1.0);
    let up = pick(FPS_HYSTERESIS);
    let rank = |fps: u32| if fps == 0 { u32::MAX } else { fps };
    if rank(down) < rank(current) {
        down
    } else if rank(up) > rank(current) {
        up
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(33);

    /// A link of `bps` with `rtt`, fed by an encoder that obeys the estimator.
    struct Sim {
        link: LinkEstimator,
        start: Instant,
        now: Instant,
        free_at: Instant,
        pending: VecDeque<(Instant, u64)>,
        worst_queue: Duration,
    }

    impl Sim {
        fn new() -> Self {
            let now = Instant::now();
            Self {
                link: LinkEstimator::default(),
                start: now,
                now,
                free_at: now,
                pending: VecDeque::new(),
                worst_queue: Duration::ZERO,
            }
        }

        /// Runs for `secs`; `source` is what the encoder would use without a cap.
        fn run(&mut self, secs: u64, bps: f64, source: f64) -> Rate {
            let rtt = Duration::from_millis(20);
            let end = self.now + Duration::from_secs(secs);
            let mut rate = Rate::default();
            self.worst_queue = Duration::ZERO;
            while self.now < end {
                while self.pending.front().is_some_and(|p| p.0 <= self.now) {
                    if let Some((at, id)) = self.pending.pop_front() {
                        self.link.on_echo(at, id);
                    }
                }
                rate = self.link.rate(self.now);
                let step = if rate.fps == 0 {
                    FRAME
                } else {
                    Duration::from_secs(1) / rate.fps
                };
                if !rate.hold {
                    let cap = if rate.bitrate_bps == 0 {
                        source
                    } else {
                        f64::from(rate.bitrate_bps).min(source)
                    };
                    let bytes = (cap * step.as_secs_f64() / 8.0) as usize;
                    let id = self.link.on_sent(self.now, bytes);
                    let start = self.free_at.max(self.now);
                    self.free_at = start + Duration::from_secs_f64(bytes as f64 * 8.0 / bps);
                    self.worst_queue = self.worst_queue.max(self.free_at - self.now);
                    self.pending.push_back((self.free_at + rtt, id));
                }
                self.now += step;
            }
            rate
        }
    }

    #[test]
    fn a_fast_link_is_never_limited() {
        let mut sim = Sim::new();
        assert_eq!(sim.run(20, 1e9, 9e6), Rate::default());
    }

    #[test]
    fn a_slow_link_settles_under_its_capacity_with_a_short_queue() {
        for bps in [8e6, 3e6, 1e6] {
            let mut sim = Sim::new();
            sim.run(20, bps, 9e6);
            let rate = sim.run(30, bps, 9e6);
            let cap = f64::from(rate.bitrate_bps);
            assert!(cap > bps * 0.4 && cap < bps * 1.1, "{bps}: cap {cap}");
            assert!(
                sim.worst_queue < Duration::from_millis(600),
                "{bps}: queue {:?} after {:?}",
                sim.worst_queue,
                sim.now - sim.start
            );
        }
    }

    #[test]
    fn a_wider_link_is_used_again_within_half_a_minute() {
        let mut sim = Sim::new();
        sim.run(30, 1e6, 9e6);
        let rate = sim.run(30, 20e6, 9e6);
        assert!(
            rate.bitrate_bps == 0 || rate.bitrate_bps > 9_000_000,
            "{rate:?}"
        );
        assert_eq!(rate.fps, 0);
    }

    #[test]
    fn a_viewer_that_never_echoes_is_left_alone() {
        let mut link = LinkEstimator::default();
        let start = Instant::now();
        link.on_sent(start, 500_000);
        assert_eq!(link.rate(start + Duration::from_secs(5)), Rate::default());
    }

    #[test]
    fn frame_rate_steps_need_headroom_to_go_back_up() {
        assert_eq!(fps_for(Some(900_000.0), 0), 15);
        assert_eq!(fps_for(Some(1_100_000.0), 15), 15);
        assert_eq!(fps_for(Some(1_300_000.0), 15), 20);
        assert_eq!(fps_for(Some(3_000_000.0), 20), 0);
        assert_eq!(fps_for(None, 10), 0);
    }

    #[test]
    fn the_strictest_viewer_wins() {
        let slow = Rate {
            bitrate_bps: 800_000,
            fps: 15,
            hold: true,
        };
        assert_eq!(Rate::default().strictest(slow), slow);
    }
}

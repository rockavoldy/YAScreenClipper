//! Numbers about the frames the capture thread handled since the engine was armed.
//!
//! Pure data structure: no Win32, no threads. The caller passes the time in, so
//! tests control the clock.

use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Samples kept per series, a few seconds of frames at 60 fps and up.
const KEPT: usize = 512;

/// How long frames are counted before the rates are refreshed.
const RATE_WINDOW: Duration = Duration::from_millis(500);

/// Middle and tail of recent durations, in milliseconds. Zero until there is a sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    pub p50: f32,
    pub p95: f32,
    pub p99: f32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameStats {
    /// Recorded frames per second, repeated ones included.
    pub recorded_fps: f32,
    /// Frames per second that showed something new. Lower than `recorded_fps` when the game is slower than the recording.
    pub new_fps: f32,
    /// Recorded frames that showed something new.
    pub new: u64,
    /// Recorded frames that repeated the last picture because nothing changed on screen.
    pub repeated: u64,
    /// Frames that were due but not recorded.
    pub dropped: u64,
    /// Time between recorded frames.
    pub interval_ms: Percentiles,
    /// How long the call to convert a frame takes. The GPU does the work later,
    /// so this doesn't include it.
    pub convert_ms: Percentiles,
    /// How long it takes to hand a frame to the encoder and collect finished
    /// packets, including any wait until the encoder is ready.
    pub encode_ms: Percentiles,
}

impl fmt::Display for FrameStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Percentiles { p50, p95, p99 } = self.interval_ms;
        write!(
            f,
            "{:.0} fps ({:.0} new), {} new, {} repeated, {} dropped, interval {p50:.1}/{p95:.1}/{p99:.1} ms",
            self.recorded_fps, self.new_fps, self.new, self.repeated, self.dropped
        )?;
        let Percentiles { p50, p95, p99 } = self.convert_ms;
        write!(f, ", convert {p50:.1}/{p95:.1}/{p99:.1} ms")?;
        let Percentiles { p50, p95, p99 } = self.encode_ms;
        write!(f, ", encode {p50:.1}/{p95:.1}/{p99:.1} ms (p50/p95/p99)")
    }
}

/// The last `KEPT` durations in milliseconds.
#[derive(Debug, Clone)]
struct Recent {
    samples: Vec<f32>,
    /// Where the next sample goes once the ring is full.
    next: usize,
}

impl Recent {
    fn new() -> Self {
        Self {
            samples: Vec::with_capacity(KEPT),
            next: 0,
        }
    }

    fn push(&mut self, took: Duration) {
        let ms = took.as_secs_f32() * 1000.0;
        if self.samples.len() < KEPT {
            self.samples.push(ms);
        } else {
            self.samples[self.next] = ms;
            self.next = (self.next + 1) % KEPT;
        }
    }

    /// Nearest-rank percentiles.
    fn percentiles(&self) -> Percentiles {
        if self.samples.is_empty() {
            return Percentiles::default();
        }
        let mut sorted = self.samples.clone();
        sorted.sort_by(f32::total_cmp);
        // Whole numbers, so that rounding can't push a rank one too high.
        let at = |percent: usize| sorted[(percent * sorted.len()).div_ceil(100) - 1];
        Percentiles {
            p50: at(50),
            p95: at(95),
            p99: at(99),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FrameTelemetry {
    new: u64,
    repeated: u64,
    dropped: u64,
    last_recorded: Option<Instant>,
    interval: Recent,
    convert: Recent,
    encode: Recent,
    /// Start of the window the rates are being counted over.
    window_start: Instant,
    window_recorded: u32,
    window_new: u32,
    recorded_fps: f32,
    new_fps: f32,
}

impl FrameTelemetry {
    pub fn new(now: Instant) -> Self {
        Self {
            new: 0,
            repeated: 0,
            dropped: 0,
            last_recorded: None,
            interval: Recent::new(),
            convert: Recent::new(),
            encode: Recent::new(),
            window_start: now,
            window_recorded: 0,
            window_new: 0,
            recorded_fps: 0.0,
            new_fps: 0.0,
        }
    }

    /// The encoder accepted a frame. `is_new` = it showed something new.
    pub fn recorded(&mut self, now: Instant, is_new: bool) {
        if is_new {
            self.new += 1;
            self.window_new += 1;
        } else {
            self.repeated += 1;
        }
        self.window_recorded += 1;
        if let Some(last) = self.last_recorded.replace(now) {
            self.interval.push(now.saturating_duration_since(last));
        }
    }

    pub fn dropped(&mut self) {
        self.dropped += 1;
    }

    pub fn converted(&mut self, took: Duration) {
        self.convert.push(took);
    }

    pub fn encoded(&mut self, took: Duration) {
        self.encode.push(took);
    }

    /// Recording is paused on purpose, so the time until the next frame is not a stutter.
    pub fn paused(&mut self) {
        self.last_recorded = None;
    }

    /// Call on every pass of the capture loop. Refreshes the two rates every 500 ms.
    pub fn tick(&mut self, now: Instant) {
        let open = now.saturating_duration_since(self.window_start);
        if open < RATE_WINDOW {
            return;
        }
        self.recorded_fps = self.window_recorded as f32 / open.as_secs_f32();
        self.new_fps = self.window_new as f32 / open.as_secs_f32();
        self.window_start = now;
        self.window_recorded = 0;
        self.window_new = 0;
    }

    /// Sorts the samples, so call it on a clone outside of the lock.
    pub fn stats(&self) -> FrameStats {
        FrameStats {
            recorded_fps: self.recorded_fps,
            new_fps: self.new_fps,
            new: self.new,
            repeated: self.repeated,
            dropped: self.dropped,
            interval_ms: self.interval.percentiles(),
            convert_ms: self.convert.percentiles(),
            encode_ms: self.encode.percentiles(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn percentiles_of_nothing_are_zero() {
        let stats = FrameTelemetry::new(Instant::now()).stats();
        assert_eq!(stats, FrameStats::default());
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let mut t = FrameTelemetry::new(Instant::now());
        for n in (1..=100).rev() {
            t.encoded(ms(n));
        }
        let p = t.stats().encode_ms;
        assert!((p.p50 - 50.0).abs() < 0.001, "{p:?}");
        assert!((p.p95 - 95.0).abs() < 0.001, "{p:?}");
        assert!((p.p99 - 99.0).abs() < 0.001, "{p:?}");
    }

    #[test]
    fn old_samples_are_forgotten_after_512() {
        let mut t = FrameTelemetry::new(Instant::now());
        for _ in 0..KEPT {
            t.converted(ms(100));
        }
        for _ in 0..KEPT {
            t.converted(ms(2));
        }
        assert!((t.stats().convert_ms.p99 - 2.0).abs() < 0.001);
        assert_eq!(t.convert.samples.len(), KEPT);
    }

    #[test]
    fn a_repeated_frame_counts_as_recorded_but_not_as_new() {
        let start = Instant::now();
        let mut t = FrameTelemetry::new(start);
        for frame in 0..60u32 {
            let now = start + Duration::from_secs(1) * frame / 60;
            t.recorded(now, frame % 3 == 0);
        }
        t.tick(start + Duration::from_secs(1));
        let stats = t.stats();
        assert_eq!(stats.recorded_fps, 60.0);
        assert_eq!(stats.new_fps, 20.0);
        assert_eq!((stats.new, stats.repeated), (20, 40));

        // Nothing more arrives, so the next window reads zero.
        t.tick(start + Duration::from_secs(2));
        assert_eq!(t.stats().recorded_fps, 0.0);
        assert_eq!(t.stats().new_fps, 0.0);
    }

    #[test]
    fn a_pause_is_not_a_stutter() {
        let start = Instant::now();
        let mut t = FrameTelemetry::new(start);
        for frame in 0..10 {
            t.recorded(start + ms(16 * frame), true);
        }
        t.paused();
        for frame in 0..10 {
            t.recorded(start + ms(60_000 + 16 * frame), true);
        }
        assert!((t.stats().interval_ms.p99 - 16.0).abs() < 0.001);
    }

    #[test]
    fn a_drop_is_only_counted_as_a_drop() {
        let mut t = FrameTelemetry::new(Instant::now());
        t.dropped();
        assert_eq!(
            t.stats(),
            FrameStats {
                dropped: 1,
                ..FrameStats::default()
            }
        );
    }

    #[test]
    fn the_stats_print_as_one_line() {
        let p = |p50, p95, p99| Percentiles { p50, p95, p99 };
        let stats = FrameStats {
            recorded_fps: 60.0,
            new_fps: 20.0,
            new: 1200,
            repeated: 2400,
            dropped: 3,
            interval_ms: p(16.7, 17.1, 20.3),
            convert_ms: p(0.4, 0.6, 0.9),
            encode_ms: p(2.1, 3.0, 4.4),
        };
        assert_eq!(
            stats.to_string(),
            "60 fps (20 new), 1200 new, 2400 repeated, 3 dropped, interval 16.7/17.1/20.3 ms, \
             convert 0.4/0.6/0.9 ms, encode 2.1/3.0/4.4 ms (p50/p95/p99)"
        );
    }
}

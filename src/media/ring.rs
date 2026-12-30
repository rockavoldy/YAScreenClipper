//! Rolling buffer of encoded packets.
//!
//! Pure data structure: no Win32, no threads, no clock. The capture and audio
//! threads push into it under one mutex, and the save path snapshots it.
//!
//! Two rules live here rather than in the threads because only the ring lock
//! can make them hold:
//!
//! * **The privacy gate.** While gated, nothing is stored. A thread that checked
//!   a flag before encoding could still push the finished frame just after the
//!   ring was cleared.
//! * **The byte cap follows the window.** Both are set by the same call, so a
//!   longer buffer can never be cut short by the cap of a shorter one.

use std::collections::VecDeque;
use std::sync::Arc;

use super::recorder::HNS_PER_SECOND;

/// Audio kept ahead of the first video packet so the muxer can align cleanly.
const AUDIO_LEAD_IN_HNS: i64 = HNS_PER_SECOND / 5;

/// How far audio may exceed the buffer window. Only matters when video is
/// missing or stalled; otherwise the oldest video packet decides.
const AUDIO_SLACK_HNS: i64 = HNS_PER_SECOND;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

/// One encoded access unit. `data` is an `Arc<[u8]>` so a full-buffer snapshot
/// is O(n) pointer copies rather than O(bytes) memcpy.
#[derive(Clone)]
pub struct EncodedPacket {
    pub track: TrackKind,
    pub data: Arc<[u8]>,
    /// Presentation timestamp in 100 ns units on the shared engine clock.
    pub pts_hns: i64,
    pub duration_hns: i64,
    pub keyframe: bool,
    /// Bumped whenever the graphics device is recreated; the muxer never emits
    /// packets from two different generations in one file.
    pub generation: u32,
}

impl EncodedPacket {
    #[inline]
    fn heap_size(&self) -> usize {
        self.data.len() + std::mem::size_of::<EncodedPacket>()
    }
}

/// Fixed-duration FIFO of encoded packets.
///
/// Eviction is GOP aligned: we never leave a buffer whose first video packet is
/// a delta frame, otherwise the flushed MP4 would start with macro-block soup.
pub struct RollingRingBuffer {
    video: VecDeque<EncodedPacket>,
    audio: VecDeque<EncodedPacket>,
    window_hns: i64,
    hard_byte_cap: usize,
    bytes: usize,
    /// Privacy gate: while set, every packet is discarded.
    gated: bool,
    /// Packets stamped earlier than this are discarded. Set when the gate
    /// lifts, because the encoders can still hand over frames that were
    /// captured before that.
    accept_from_hns: i64,
}

impl RollingRingBuffer {
    pub fn new(window_seconds: u32, bitrate_kbps: u32) -> Self {
        Self {
            video: VecDeque::with_capacity(window_seconds as usize * 120),
            audio: VecDeque::with_capacity(window_seconds as usize * 60),
            window_hns: window_seconds as i64 * HNS_PER_SECOND,
            hard_byte_cap: byte_cap(window_seconds, bitrate_kbps),
            bytes: 0,
            gated: false,
            accept_from_hns: i64::MIN,
        }
    }

    /// Empties and resizes the ring for a new engine run. The privacy gate
    /// survives, so a restart can never open it.
    pub fn reset(&mut self, window_seconds: u32, bitrate_kbps: u32) {
        let gated = self.gated;
        *self = Self::new(window_seconds, bitrate_kbps);
        self.gated = gated;
    }

    /// Changes the length of a live ring. `bitrate_kbps` is what the running
    /// encoder produces, which sizes the byte cap.
    pub fn set_window(&mut self, window_seconds: u32, bitrate_kbps: u32) {
        self.window_hns = window_seconds as i64 * HNS_PER_SECOND;
        self.hard_byte_cap = byte_cap(window_seconds, bitrate_kbps);
        self.prune();
    }

    /// Closing the gate drops everything already held. Opening it accepts only
    /// packets stamped from `now_hns` on.
    pub fn set_gated(&mut self, gated: bool, now_hns: i64) {
        if gated {
            self.clear();
        } else if self.gated {
            self.accept_from_hns = now_hns;
        }
        self.gated = gated;
    }

    pub fn push(&mut self, pkt: EncodedPacket) {
        if self.gated || pkt.pts_hns < self.accept_from_hns {
            return;
        }
        self.bytes += pkt.heap_size();
        match pkt.track {
            TrackKind::Video => self.video.push_back(pkt),
            TrackKind::Audio => self.audio.push_back(pkt),
        }
        self.prune();
    }

    fn newest_pts(&self) -> i64 {
        self.video.back().map(|p| p.pts_hns).unwrap_or(0)
    }

    /// Drop whole GOPs from the front until the window (and the hard byte cap)
    /// is satisfied.
    fn prune(&mut self) {
        let newest = self.newest_pts();
        let cutoff = newest - self.window_hns;

        loop {
            let over_time = self
                .video
                .front()
                .map(|p| p.pts_hns < cutoff)
                .unwrap_or(false);
            let over_bytes = self.bytes > self.hard_byte_cap;
            if !(over_time || over_bytes) || self.video.len() < 2 {
                break;
            }

            // Pop the leading GOP: the current key frame plus every delta frame
            // that depends on it.
            if let Some(front) = self.video.pop_front() {
                self.bytes -= front.heap_size().min(self.bytes);
            }
            while let Some(next) = self.video.front() {
                if next.keyframe {
                    break;
                }
                let p = self.video.pop_front().unwrap();
                self.bytes -= p.heap_size().min(self.bytes);
            }
        }

        // Audio is independent of GOPs: clip it to the oldest surviving video
        // packet, minus a short lead-in. It is also limited to the window by
        // its own clock, because with no video (or stalled video) there is
        // nothing else to evict it.
        let video_cutoff = self
            .video
            .front()
            .map(|p| p.pts_hns - AUDIO_LEAD_IN_HNS)
            .unwrap_or(i64::MIN);
        let window_cutoff = self
            .audio
            .back()
            .map(|p| p.pts_hns - self.window_hns - AUDIO_SLACK_HNS)
            .unwrap_or(i64::MIN);
        let audio_cutoff = video_cutoff.max(window_cutoff);
        while let Some(front) = self.audio.front() {
            if front.pts_hns >= audio_cutoff {
                break;
            }
            let p = self.audio.pop_front().unwrap();
            self.bytes -= p.heap_size().min(self.bytes);
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn video_frames(&self) -> usize {
        self.video.len()
    }

    pub fn span_seconds(&self) -> f32 {
        match (self.video.front(), self.video.back()) {
            (Some(a), Some(b)) => ((b.pts_hns + b.duration_hns - a.pts_hns) as f64
                / HNS_PER_SECOND as f64) as f32,
            _ => 0.0,
        }
    }

    pub fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.bytes = 0;
    }

    /// Cheap snapshot used by the Alt+C flush. Only the newest `generation`
    /// survives and the video track always starts on a key frame.
    pub fn snapshot(&self, max_seconds: Option<f32>) -> (Vec<EncodedPacket>, Vec<EncodedPacket>) {
        let generation = self.video.back().map(|p| p.generation).unwrap_or(0);
        let newest = self.newest_pts();
        let lower_bound = match max_seconds {
            Some(s) => newest - (s as f64 * HNS_PER_SECOND as f64) as i64,
            None => i64::MIN,
        };

        // Find the first key frame at or after the lower bound (walking back so
        // we keep as much history as the user asked for).
        let mut start_idx = 0usize;
        for (i, p) in self.video.iter().enumerate() {
            if p.generation == generation && p.keyframe && p.pts_hns >= lower_bound {
                start_idx = i;
                break;
            }
            if p.generation == generation && p.keyframe {
                start_idx = i; // keep the newest key frame that is still older
            }
        }

        let video: Vec<EncodedPacket> = self
            .video
            .iter()
            .skip(start_idx)
            .filter(|p| p.generation == generation)
            .cloned()
            .collect();

        let audio_start = video.first().map(|p| p.pts_hns).unwrap_or(0);
        let audio: Vec<EncodedPacket> = self
            .audio
            .iter()
            .filter(|p| p.generation == generation && p.pts_hns + p.duration_hns >= audio_start)
            .cloned()
            .collect();

        (video, audio)
    }
}

fn byte_cap(window_seconds: u32, bitrate_kbps: u32) -> usize {
    // 1.6x head room over the nominal bitrate covers VBV overshoot on scene
    // cuts. Clamped so a mis-typed config can never eat the machine's RAM.
    let nominal_mb = (window_seconds as u64 * bitrate_kbps as u64) / 8 / 1024;
    let cap_mb = ((nominal_mb as f64 * 1.6) as usize).clamp(24, 1536);
    cap_mb * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: i64 = 60;
    const KBPS: u32 = 12_000;
    const FRAME_HNS: i64 = HNS_PER_SECOND / FPS;
    const AAC_HNS: i64 = 1024 * HNS_PER_SECOND / 48_000;

    /// Feeds packets the way the engine does. Payloads share one allocation per
    /// track, so filling minutes of video costs no real memory while the ring
    /// still accounts for every byte.
    struct Feed {
        video: Arc<[u8]>,
        audio: Arc<[u8]>,
        frame: i64,
        audio_frame: i64,
        generation: u32,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                video: vec![0u8; KBPS as usize * 1000 / 8 / FPS as usize].into(),
                audio: vec![0u8; 512].into(),
                frame: 0,
                audio_frame: 0,
                generation: 1,
            }
        }

        fn now_hns(&self) -> i64 {
            self.frame * FRAME_HNS
        }

        /// One key frame per second, like the default GOP.
        fn video_packet(&mut self) -> EncodedPacket {
            let frame = self.frame;
            self.frame += 1;
            EncodedPacket {
                track: TrackKind::Video,
                data: Arc::clone(&self.video),
                pts_hns: frame * FRAME_HNS,
                duration_hns: FRAME_HNS,
                keyframe: frame % FPS == 0,
                generation: self.generation,
            }
        }

        fn audio_packet(&mut self) -> EncodedPacket {
            let frame = self.audio_frame;
            self.audio_frame += 1;
            EncodedPacket {
                track: TrackKind::Audio,
                data: Arc::clone(&self.audio),
                pts_hns: frame * AAC_HNS,
                duration_hns: AAC_HNS,
                keyframe: true,
                generation: self.generation,
            }
        }

        fn seconds(&mut self, ring: &mut RollingRingBuffer, seconds: i64) {
            for _ in 0..seconds * FPS {
                let pkt = self.video_packet();
                ring.push(pkt);
                while self.audio_frame * AAC_HNS < self.now_hns() {
                    let pkt = self.audio_packet();
                    ring.push(pkt);
                }
            }
        }
    }

    fn is_empty(ring: &RollingRingBuffer) -> bool {
        ring.video.is_empty() && ring.audio.is_empty() && ring.bytes() == 0
    }

    fn audio_span_hns(ring: &RollingRingBuffer) -> i64 {
        ring.audio.back().unwrap().pts_hns - ring.audio.front().unwrap().pts_hns
    }

    #[test]
    fn eviction_drops_whole_gops() {
        let mut ring = RollingRingBuffer::new(5, KBPS);
        let mut feed = Feed::new();
        for _ in 0..12 * FPS {
            let pkt = feed.video_packet();
            ring.push(pkt);
            assert!(
                ring.video.front().unwrap().keyframe,
                "the ring must never start on a delta frame"
            );
        }
        // GOP alignment costs at most one GOP of the window.
        let span = ring.span_seconds();
        assert!((4.0..=5.1).contains(&span), "held {span} s");
    }

    #[test]
    fn byte_accounting_survives_eviction() {
        let mut ring = RollingRingBuffer::new(5, KBPS);
        Feed::new().seconds(&mut ring, 20);
        let held: usize = ring
            .video
            .iter()
            .chain(ring.audio.iter())
            .map(|p| p.heap_size())
            .sum();
        assert_eq!(ring.bytes(), held);
    }

    #[test]
    fn a_snapshot_starts_on_a_key_frame() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        Feed::new().seconds(&mut ring, 20);

        let (video, audio) = ring.snapshot(None);
        assert!(video[0].keyframe);
        assert_eq!(video.len(), 20 * FPS as usize);
        assert!(!audio.is_empty());

        // A partial save cuts at a key frame inside the requested range, and
        // brings only the audio that overlaps it.
        let (video, audio) = ring.snapshot(Some(7.5));
        assert!(video[0].keyframe);
        let seconds = video.len() as f32 / FPS as f32;
        assert!((6.5..=7.6).contains(&seconds), "saved {seconds} s");
        assert!(audio[0].pts_hns + audio[0].duration_hns >= video[0].pts_hns);
    }

    #[test]
    fn a_snapshot_keeps_only_the_newest_generation() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        let mut feed = Feed::new();
        feed.seconds(&mut ring, 5);
        feed.generation = 2; // the graphics device was recreated
        feed.seconds(&mut ring, 3);

        let (video, audio) = ring.snapshot(None);
        assert_eq!(video.len(), 3 * FPS as usize);
        assert!(video.iter().chain(&audio).all(|p| p.generation == 2));
        assert!(video[0].keyframe);
    }

    #[test]
    fn nothing_is_stored_while_gated() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        let mut feed = Feed::new();
        feed.seconds(&mut ring, 5);

        ring.set_gated(true, feed.now_hns());
        assert!(is_empty(&ring), "closing the gate drops the history");

        // The frame that was already being encoded lands right after.
        let in_flight = feed.video_packet();
        ring.push(in_flight);
        feed.seconds(&mut ring, 60);
        assert!(is_empty(&ring), "video and audio are both refused");
    }

    #[test]
    fn frames_from_before_the_gate_lifted_are_refused() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        let mut feed = Feed::new();
        ring.set_gated(true, 0);
        // Still inside the encoders when the gate lifts.
        let late_video = feed.video_packet();
        let late_audio = feed.audio_packet();
        feed.frame = FPS;
        let lifted_at = feed.now_hns();
        // The AAC frame that straddles the moment the gate lifts.
        feed.audio_frame = lifted_at / AAC_HNS;
        assert!(feed.audio_frame * AAC_HNS < lifted_at);

        ring.set_gated(false, lifted_at);
        ring.push(late_video);
        ring.push(late_audio);
        assert!(is_empty(&ring));

        feed.seconds(&mut ring, 5);
        let (video, audio) = ring.snapshot(None);
        assert_eq!(video.len(), 5 * FPS as usize);
        assert!(video.iter().chain(&audio).all(|p| p.pts_hns >= lifted_at));
        // Both tracks resume together, so the clip stays in sync.
        assert!((audio[0].pts_hns - video[0].pts_hns).abs() <= AAC_HNS);
    }

    #[test]
    fn opening_an_open_gate_changes_nothing() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        let mut feed = Feed::new();
        feed.seconds(&mut ring, 5);
        let before = ring.bytes();
        ring.set_gated(false, i64::MAX);
        feed.seconds(&mut ring, 1);
        assert!(ring.bytes() > before);
    }

    #[test]
    fn a_restart_keeps_the_gate_closed() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        ring.set_gated(true, 0);
        ring.reset(60, KBPS);
        Feed::new().seconds(&mut ring, 2);
        assert!(is_empty(&ring));
    }

    #[test]
    fn a_restart_forgets_the_old_clock() {
        // Every run re-anchors the clock at zero, so a threshold from the
        // previous run would refuse everything.
        let mut ring = RollingRingBuffer::new(30, KBPS);
        ring.set_gated(true, 0);
        ring.set_gated(false, 3_600 * HNS_PER_SECOND);
        ring.reset(30, KBPS);
        Feed::new().seconds(&mut ring, 2);
        assert_eq!(ring.video_frames(), 2 * FPS as usize);
    }

    #[test]
    fn audio_without_video_is_limited_to_the_window() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        let mut feed = Feed::new();
        let mut peak = 0;
        // One hour of audio and not a single video frame.
        for _ in 0..3_600 * 48_000 / 1024 {
            let pkt = feed.audio_packet();
            ring.push(pkt);
            peak = peak.max(ring.bytes());
        }
        assert!(audio_span_hns(&ring) <= 30 * HNS_PER_SECOND + AUDIO_SLACK_HNS);
        assert!(peak < 1024 * 1024, "grew to {peak} bytes");
    }

    #[test]
    fn audio_is_limited_when_video_stalls() {
        let mut ring = RollingRingBuffer::new(30, KBPS);
        let mut feed = Feed::new();
        feed.seconds(&mut ring, 10);
        for _ in 0..600 * 48_000 / 1024 {
            let pkt = feed.audio_packet();
            ring.push(pkt);
        }
        assert!(audio_span_hns(&ring) <= 30 * HNS_PER_SECOND + AUDIO_SLACK_HNS);
    }

    #[test]
    fn a_longer_window_is_held_in_full_without_a_restart() {
        // (armed at, changed to). With the byte cap left at its old value these
        // held little more than a third of the new length.
        for (armed, changed) in [(15u32, 60u32), (30, 120), (60, 300)] {
            let mut ring = RollingRingBuffer::new(armed, KBPS);
            let mut feed = Feed::new();
            feed.seconds(&mut ring, armed as i64);
            ring.set_window(changed, KBPS);
            feed.seconds(&mut ring, changed as i64 + 30);

            let span = ring.span_seconds();
            // At most one GOP short, because eviction is GOP aligned.
            assert!(
                span >= changed as f32 - 1.0,
                "{armed} s -> {changed} s held only {span} s"
            );
        }
    }

    #[test]
    fn a_shorter_window_applies_at_once() {
        let mut ring = RollingRingBuffer::new(60, KBPS);
        Feed::new().seconds(&mut ring, 60);
        ring.set_window(15, KBPS);
        assert!(ring.span_seconds() <= 15.1);
    }

    #[test]
    fn the_byte_cap_still_bounds_an_overshooting_encoder() {
        // Configured for 3 Mbps, fed 12 Mbps.
        let mut ring = RollingRingBuffer::new(60, 3_000);
        Feed::new().seconds(&mut ring, 60);
        assert!(ring.bytes() <= byte_cap(60, 3_000));
        assert!(ring.video.front().unwrap().keyframe);
    }
}

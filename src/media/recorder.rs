//! YAScreenClipper capture engine.
//!
//! Pipeline (all GPU resident, zero CPU readback of pixel data):
//!
//! ```text
//!  IDXGIOutputDuplication ──► ID3D11Texture2D (B8G8R8A8)
//!            │
//!            ├─► ID3D11VideoProcessor  (BGRA ➜ NV12, scale, full/limited range)
//!            │
//!            └─► IMFTransform (hardware H.264/HEVC MFT: NVENC / AMF / QSV)
//!                        │
//!                        └─► EncodedPacket ──► ring::RollingRingBuffer (Arc<[u8]>)
//!                                                        │
//!                          Alt+C ──────────────────────► IMFSinkWriter ➜ .mp4
//! ```
//!
//! Design notes
//! * The ring buffer stores **already encoded** H.264 access units, which is why
//!   120 s of 1080p60 costs ~90 MB of RAM at 6 Mbit/s instead of ~45 GB of raw
//!   BGRA. Idle footprint (buffer disarmed) stays below 20 MB.
//! * Every frame payload lives behind an `Arc<[u8]>`, so flushing the buffer to
//!   disk is a pointer-copy snapshot: the capture thread is blocked for tens of
//!   microseconds, not milliseconds.
//! * If the desktop is composited in 16-bit float (HDR, Windows 11 Auto Colour
//!   Management, 10-bit output) the duplicates arrive as
//!   `R16G16B16A16_FLOAT`. A full-screen pass copies those to BGRA8 first,
//!   because several GPUs accept FP16 only as a video-processor *output*
//!   format. The surface format is taken from the frame itself — the
//!   `DXGI_OUTDUPL_DESC` mode description can disagree with it.
//! * All DXGI/D3D11 error paths funnel through [`is_device_lost`] and trigger a
//!   full, allocation-free-ish rebuild of the graphics stack while keeping the
//!   already-captured history intact.

#![allow(clippy::too_many_arguments)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

#[cfg(windows)]
use super::encoder_events::{EncoderEvent, EventLedger, Next};
use super::ring::{EncodedPacket, RollingRingBuffer, TrackKind};
use super::telemetry::{FrameStats, FrameTelemetry};

// ---------------------------------------------------------------------------
// Public data model (mirrored 1:1 by `src/lib/types.ts` on the frontend)
// ---------------------------------------------------------------------------

/// 100-nanosecond units: the native Media Foundation time base.
pub const HNS_PER_SECOND: i64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EncoderVendor {
    Nvenc,
    AmdAmf,
    IntelQsv,
    VideoToolbox,
    Vaapi,
    MediaFoundationSoftware,
    FfmpegSoftware,
    Unavailable,
}

impl EncoderVendor {
    pub fn label(self) -> &'static str {
        match self {
            EncoderVendor::Nvenc => "NVIDIA NVENC",
            EncoderVendor::AmdAmf => "AMD AMF (VCE)",
            EncoderVendor::IntelQsv => "Intel Quick Sync",
            EncoderVendor::VideoToolbox => "Apple VideoToolbox",
            EncoderVendor::Vaapi => "VA-API (AMD / Intel)",
            EncoderVendor::MediaFoundationSoftware => "Media Foundation (software)",
            EncoderVendor::FfmpegSoftware => "Software (FFmpeg)",
            EncoderVendor::Unavailable => "Unavailable",
        }
    }

    /// Hardware encoders get the low-latency + async unlock treatment.
    pub fn is_hardware(self) -> bool {
        matches!(
            self,
            EncoderVendor::Nvenc
                | EncoderVendor::AmdAmf
                | EncoderVendor::IntelQsv
                | EncoderVendor::VideoToolbox
                | EncoderVendor::Vaapi
        )
    }

    #[cfg(windows)]
    fn from_friendly_name(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.contains("nvidia") || n.contains("nvenc") {
            EncoderVendor::Nvenc
        } else if n.contains("amd") || n.contains("amf") || n.contains("radeon") {
            EncoderVendor::AmdAmf
        } else if n.contains("intel") || n.contains("quick sync") || n.contains("qsv") {
            EncoderVendor::IntelQsv
        } else {
            EncoderVendor::MediaFoundationSoftware
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderInfo {
    pub vendor: EncoderVendor,
    pub friendly_name: String,
    pub codec: String,
    pub hardware: bool,
    pub adapter_name: String,
    pub dedicated_vram_mb: u64,
}

impl Default for EncoderInfo {
    fn default() -> Self {
        Self {
            vendor: EncoderVendor::Unavailable,
            friendly_name: "Not initialised".into(),
            codec: "H.264".into(),
            hardware: false,
            adapter_name: "—".into(),
            dedicated_vram_mb: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
}

/// How the hardware encoder spends the bitrate budget.
///
/// The values map 1:1 onto Media Foundation's
/// `CODECAPI_AVEncCommonRateControlMode`: CBR keeps the ring-buffer memory
/// ceiling predictable, VBR/Quality trade that predictability for image
/// quality at the same average bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RateControl {
    #[default]
    Cbr,
    Vbr,
    /// Constant quality (CQ): the encoder targets [`RecorderConfig::quality_level`]
    /// instead of an average bitrate.
    Quality,
}

impl RateControl {
    pub fn as_str(self) -> &'static str {
        match self {
            RateControl::Cbr => "CBR",
            RateControl::Vbr => "VBR",
            RateControl::Quality => "CQ",
        }
    }

    /// `eAVEncCommonRateControlMode_*` from `codecapi.h`.
    #[cfg(windows)]
    fn codec_mode(self) -> u32 {
        match self {
            RateControl::Cbr => 0,
            // Peak-constrained VBR: the configured bitrate is an average with a
            // bounded peak, which keeps the ring cap honest.
            RateControl::Vbr => 1,
            RateControl::Quality => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecorderConfig {
    pub buffer_seconds: u32,
    pub target_fps: u32,
    /// 0 = native monitor resolution.
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
    pub rate_control: RateControl,
    /// Seconds between key frames. Longer GOPs compress better but make short
    /// clips start later (a clip always begins on a key frame).
    pub gop_seconds: u32,
    /// CQ target (1-100, higher is better), only used by [`RateControl::Quality`].
    pub quality_level: u32,
    pub monitor_index: u32,
    pub capture_system_audio: bool,
    pub capture_microphone: bool,
    /// Mix balance for the *system* audio source, 0-100 (100 = unity gain).
    pub game_volume: u32,
    /// Mix balance for the microphone source, 0-100 (100 = unity gain).
    pub mic_volume: u32,
    pub output_dir: PathBuf,
    /// Per-game subfolder the next flush lands in (None = output root).
    pub output_subfolder: Option<String>,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            buffer_seconds: 60,
            target_fps: 60,
            width: 0,
            height: 0,
            bitrate_kbps: 12_000,
            codec: Codec::H264,
            rate_control: RateControl::Cbr,
            gop_seconds: 1,
            quality_level: 80,
            monitor_index: 0,
            capture_system_audio: true,
            capture_microphone: false,
            game_volume: 100,
            mic_volume: 100,
            output_dir: default_output_dir(),
            output_subfolder: None,
        }
    }
}

impl RecorderConfig {
    /// Whether going from `self` to `next` takes an encoder restart, which
    /// empties the replay buffer. The other fields apply to a running engine.
    pub fn needs_restart(&self, next: &RecorderConfig) -> bool {
        // No `..`: a new field has to be put on one side or the other.
        let Self {
            buffer_seconds: _,
            target_fps,
            width,
            height,
            bitrate_kbps,
            codec,
            rate_control,
            gop_seconds,
            quality_level,
            monitor_index,
            capture_system_audio,
            capture_microphone,
            game_volume: _,
            mic_volume: _,
            output_dir: _,
            output_subfolder: _,
        } = self;
        *target_fps != next.target_fps
            || *width != next.width
            || *height != next.height
            || *bitrate_kbps != next.bitrate_kbps
            || *codec != next.codec
            || *rate_control != next.rate_control
            || *gop_seconds != next.gop_seconds
            || *quality_level != next.quality_level
            || *monitor_index != next.monitor_index
            || *capture_system_audio != next.capture_system_audio
            || *capture_microphone != next.capture_microphone
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EngineState {
    Idle,
    Starting,
    Buffering,
    Recovering,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStats {
    pub state: EngineState,
    /// A save is writing its file. Separate from `state`, because the engine can
    /// stop, fail or recover while that happens.
    pub flushing: bool,
    pub encoder: EncoderInfo,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    /// Configured encode bitrate (kbps) — shown on the HUD / deck.
    pub bitrate_kbps: u32,
    /// What happened to the frames since the engine was armed.
    pub frames: FrameStats,
    pub buffer_seconds: u32,
    pub buffered_seconds: f32,
    pub ring_bytes: u64,
    pub ring_frames: u32,
    pub process_rss_bytes: u64,
    /// Memory only this process uses, paged out or not. Windows can trim the
    /// working set, so this is the one that shows a leak.
    pub process_private_bytes: u64,
    pub device_resets: u32,
    pub audio_system: bool,
    pub audio_mic: bool,
    pub audio_drift_ms: f32,
    /// `Some(reason)` when the WASAPI/AAC audio path could not produce audio
    /// (e.g. the render device is held in exclusive mode by a game). Null when
    /// audio is healthy or disabled. The UI surfaces this on the deck.
    pub audio_error: Option<String>,
    /// Privacy mode: a game is *not* in the foreground, so the engine is
    /// dropping frames and no gameplay is accumulating in the ring buffer.
    pub privacy_active: bool,
    pub uptime_seconds: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipWriteResult {
    pub path: String,
    pub file_name: String,
    pub duration_seconds: f32,
    pub size_bytes: u64,
    pub flush_ms: f32,
    pub timing: FlushTiming,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
}

/// Where the time of a save went, in milliseconds.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct FlushTiming {
    /// Copying the packet list, which holds up the capture thread.
    pub snapshot: f32,
    /// Creating the file and handing over every packet.
    pub write: f32,
    /// Waiting for Media Foundation to finish the file.
    pub finalize: f32,
}

/// Anything that can go wrong in the engine. Converted to a plain `String` at
/// the IPC boundary so the frontend never has to know about HRESULTs.
#[derive(Debug, thiserror::Error)]
pub enum RecorderError {
    #[error("capture engine is not running")]
    NotRunning,
    #[error("capture engine is already running")]
    AlreadyRunning,
    #[error("the app is shutting down")]
    ShuttingDown,
    #[error("no frames in the rolling buffer yet")]
    EmptyBuffer,
    #[error("no compatible hardware encoder found (need NVENC, AMD AMF or Intel QSV)")]
    NoEncoder,
    #[error("monitor index {0} does not exist")]
    NoSuchMonitor(u32),
    #[error("graphics device lost and could not be recreated: {0}")]
    DeviceLost(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("windows api error: {0}")]
    Win(String),
    #[error("{0}")]
    Other(String),
}

pub type RResult<T> = Result<T, RecorderError>;

impl From<std::io::Error> for RecorderError {
    fn from(e: std::io::Error) -> Self {
        RecorderError::Io(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Shared engine state
// ---------------------------------------------------------------------------

struct SharedState {
    running: AtomicBool,
    stop_requested: AtomicBool,
    pub(super) force_device_reset: AtomicBool,
    /// Lets the capture thread skip encoding while privacy mode has paused
    /// capture. The guarantee that nothing is stored is the ring's own gate;
    /// both change together in [`CaptureEngine::set_privacy_gate`].
    privacy_gate: AtomicBool,
    /// Set for the duration of a save, see [`FlushFlag`].
    flushing: AtomicBool,
    generation: Arc<AtomicU32>,
    frames: Mutex<FrameTelemetry>,
    device_resets: AtomicU32,
    started_at: Mutex<Option<Instant>>,
    state: RwLock<EngineState>,
    last_error: RwLock<Option<String>>,
    encoder: RwLock<EncoderInfo>,
    dimensions: RwLock<(u32, u32)>,
    audio_drift_ms: RwLock<f32>,
    /// Shared with the audio thread, hence the `Arc`.
    ring: Arc<Mutex<RollingRingBuffer>>,
    qpc_origin: AtomicI64,
    qpc_freq: AtomicI64,
    #[cfg(not(windows))]
    clock_origin: Mutex<Instant>,
}

impl SharedState {
    fn new(cfg: &RecorderConfig) -> Self {
        Self {
            running: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            force_device_reset: AtomicBool::new(false),
            privacy_gate: AtomicBool::new(false),
            flushing: AtomicBool::new(false),
            generation: Arc::new(AtomicU32::new(1)),
            frames: Mutex::new(FrameTelemetry::new(Instant::now())),
            device_resets: AtomicU32::new(0),
            started_at: Mutex::new(None),
            state: RwLock::new(EngineState::Idle),
            last_error: RwLock::new(None),
            encoder: RwLock::new(EncoderInfo::default()),
            dimensions: RwLock::new((0, 0)),
            audio_drift_ms: RwLock::new(0.0),
            ring: Arc::new(Mutex::new(RollingRingBuffer::new(
                cfg.buffer_seconds,
                cfg.bitrate_kbps,
            ))),
            qpc_origin: {
                #[cfg(windows)]
                {
                    let mut now = 0i64;
                    unsafe {
                        let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut now);
                    }
                    AtomicI64::new(now)
                }
                #[cfg(not(windows))]
                {
                    AtomicI64::new(0)
                }
            },
            qpc_freq: {
                #[cfg(windows)]
                {
                    let mut freq = 0i64;
                    unsafe {
                        let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut freq);
                    }
                    AtomicI64::new(if freq == 0 { 10_000_000 } else { freq })
                }
                #[cfg(not(windows))]
                {
                    AtomicI64::new(HNS_PER_SECOND)
                }
            },
            #[cfg(not(windows))]
            clock_origin: Mutex::new(Instant::now()),
        }
    }

    fn set_state(&self, s: EngineState) {
        *self.state.write() = s;
    }

    /// Re-anchors the engine clock to "now". Called when the engine is armed so
    /// audio and video share one epoch.
    fn reanchor_clock(&self) {
        #[cfg(windows)]
        {
            let mut now = 0i64;
            let mut freq = 0i64;
            unsafe {
                let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut now);
                let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut freq);
            }
            self.qpc_origin.store(now, Ordering::Release);
            self.qpc_freq
                .store(if freq == 0 { 10_000_000 } else { freq }, Ordering::Release);
        }
        #[cfg(not(windows))]
        {
            *self.clock_origin.lock() = Instant::now();
            self.qpc_origin.store(0, Ordering::Release);
            self.qpc_freq.store(HNS_PER_SECOND, Ordering::Release);
        }
    }

    /// Copies the samples first, so that sorting them never holds up the
    /// capture thread.
    fn frame_stats(&self) -> FrameStats {
        let frames = self.frames.lock().clone();
        frames.stats()
    }

    /// "Now" on the clock that stamps packets.
    fn now_hns(&self) -> i64 {
        #[cfg(windows)]
        {
            win::QpcClock::from_shared(
                self.qpc_origin.load(Ordering::Acquire),
                self.qpc_freq.load(Ordering::Acquire),
            )
            .now_hns()
        }
        #[cfg(not(windows))]
        {
            (self.clock_origin.lock().elapsed().as_nanos() / 100) as i64
        }
    }

    fn fail(&self, msg: impl Into<String>) {
        let msg = msg.into();
        log::error!("[yascreenclipper::recorder] {msg}");
        *self.last_error.write() = Some(msg);
        self.set_state(EngineState::Error);
    }
}

fn elapsed_ms(since: Instant) -> f32 {
    since.elapsed().as_secs_f32() * 1000.0
}

pub fn default_output_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            return PathBuf::from(profile).join("Videos").join("YAScreenClipper");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Movies").join("YAScreenClipper");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(videos) = std::env::var_os("XDG_VIDEOS_DIR") {
            return PathBuf::from(videos).join("YAScreenClipper");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Videos").join("YAScreenClipper");
        }
    }
    std::env::temp_dir().join("YAScreenClipper")
}

// ---------------------------------------------------------------------------
// CaptureEngine - the public facade used by `commands.rs`
// ---------------------------------------------------------------------------

/// Marks a save as running for as long as it lives, so every way out of
/// [`CaptureEngine::flush_to_disk`] clears the flag.
struct FlushFlag<'a>(&'a AtomicBool);

impl<'a> FlushFlag<'a> {
    fn raise(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for FlushFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Joins `handle`, giving up at `deadline` if there is one. Returns whether the
/// thread finished; if it did not, it is left running detached.
pub(super) fn join_by(handle: std::thread::JoinHandle<()>, deadline: Option<Instant>) -> bool {
    if let Some(deadline) = deadline {
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let _ = handle.join();
    true
}

/// # Locks
///
/// `lifecycle` → `config` → (the caller's settings) → `ring`, always in that
/// order. The config closures passed to [`start`](Self::start),
/// [`restart`](Self::restart) and [`apply_live`](Self::apply_live) run while
/// `config` is held, so whichever call comes last has read the newest settings.
/// They must not call back into the engine, and callers must not hold a
/// settings *write* lock across these calls.
pub struct CaptureEngine {
    shared: Arc<SharedState>,
    /// Serialises start, stop and restart. The value is whether the engine is
    /// meant to be armed: a failed restart leaves it set, so the next settings
    /// change tries again, while a disarm clears it and cancels restarts that
    /// were still waiting for the lock.
    lifecycle: Mutex<bool>,
    /// Set once, on quit. Nothing starts after that.
    closing: AtomicBool,
    config: RwLock<RecorderConfig>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    audio: Mutex<Option<crate::media::audio::AudioCapture>>,
    /// Written by the audio thread: the reason audio is unavailable, if any.
    audio_error: Arc<parking_lot::Mutex<Option<String>>>,
    /// Live mix levels (permille, 0-1000) shared with the audio thread.
    game_gain: Arc<AtomicU32>,
    mic_gain: Arc<AtomicU32>,
    /// Set by the muxer thread once the first flush produced a valid header.
    video_format: Arc<Mutex<Option<VideoFormatHeader>>>,
}

/// Everything the muxer needs to describe the elementary stream without
/// re-negotiating with the encoder (SPS/PPS live in `sequence_header`).
#[derive(Clone, Default)]
pub struct VideoFormatHeader {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate: u32,
    pub profile: u32,
    pub codec: u8, // 0 = H.264, 1 = HEVC
    pub sequence_header: Vec<u8>,
}

impl CaptureEngine {
    pub fn new() -> Self {
        let cfg = RecorderConfig::default();
        Self {
            shared: Arc::new(SharedState::new(&cfg)),
            lifecycle: Mutex::new(false),
            closing: AtomicBool::new(false),
            config: RwLock::new(cfg),
            worker: Mutex::new(None),
            audio: Mutex::new(None),
            audio_error: Arc::new(parking_lot::Mutex::new(None)),
            game_gain: Arc::new(AtomicU32::new(1000)),
            mic_gain: Arc::new(AtomicU32::new(1000)),
            video_format: Arc::new(Mutex::new(None)),
        }
    }

    pub fn config(&self) -> RecorderConfig {
        self.config.read().clone()
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// Tests have no GPU to run the engine on.
    #[cfg(test)]
    pub(crate) fn pretend_running(&self, running: bool) {
        self.shared.running.store(running, Ordering::Release);
    }

    pub fn stats(&self) -> EngineStats {
        let cfg = self.config.read().clone();
        let frames = self.shared.frame_stats();
        let memory = process_memory();
        let ring = self.shared.ring.lock();
        let (w, h) = *self.shared.dimensions.read();

        EngineStats {
            state: *self.shared.state.read(),
            flushing: self.shared.flushing.load(Ordering::Acquire),
            encoder: self.shared.encoder.read().clone(),
            width: w,
            height: h,
            target_fps: cfg.target_fps,
            bitrate_kbps: cfg.bitrate_kbps,
            frames,
            buffer_seconds: cfg.buffer_seconds,
            buffered_seconds: ring.span_seconds(),
            ring_bytes: ring.bytes() as u64,
            ring_frames: ring.video_frames() as u32,
            process_rss_bytes: memory.working_set,
            process_private_bytes: memory.private,
            device_resets: self.shared.device_resets.load(Ordering::Relaxed),
            audio_system: cfg.capture_system_audio,
            audio_mic: cfg.capture_microphone,
            audio_drift_ms: *self.shared.audio_drift_ms.read(),
            audio_error: self.audio_error.lock().clone(),
            privacy_active: self.shared.privacy_gate.load(Ordering::Acquire),
            uptime_seconds: self
                .shared
                .started_at
                .lock()
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0),
            last_error: self.shared.last_error.read().clone(),
        }
    }

    /// Boots the whole pipeline. Returns as soon as the first key frame has
    /// landed in the ring buffer (or after 2 s, whichever comes first) so the
    /// UI can show "armed" without lying.
    ///
    /// `config` is called once this call owns the engine, not before, so a
    /// request that had to wait still starts with the newest settings.
    pub fn start(&self, config: impl FnOnce() -> RecorderConfig) -> RResult<EngineStats> {
        let mut armed = self.lifecycle.lock();
        let stats = self.start_locked(config)?;
        *armed = true;
        Ok(stats)
    }

    /// Rebuilds the pipeline, for settings that are fixed when it starts.
    ///
    /// Does nothing if the engine was disarmed while this call waited.
    pub fn restart(&self, config: impl FnOnce() -> RecorderConfig) -> RResult<EngineStats> {
        let armed = self.lifecycle.lock();
        if !*armed {
            return Ok(self.stats());
        }
        self.stop_locked(None);
        self.start_locked(config)
    }

    pub fn stop(&self) {
        let mut armed = self.lifecycle.lock();
        *armed = false;
        self.stop_locked(None);
    }

    /// Final stop, for quitting. Gives up at `deadline`, because the capture
    /// thread can block inside the encoder driver and the process is about to
    /// end anyway. Later calls return at once.
    pub fn shutdown(&self, deadline: Instant) {
        if self.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        // Cuts short a start that is still waiting for its first frame.
        self.shared.stop_requested.store(true, Ordering::Release);
        let stopped = match self.lifecycle.try_lock_until(deadline) {
            Some(mut armed) => {
                *armed = false;
                self.stop_locked(Some(deadline))
            }
            None => false,
        };
        if !stopped {
            log::warn!("[yascreenclipper] the capture engine did not stop in time; quitting anyway");
        }
    }

    /// Makes `config` the engine's current one and sizes an empty ring for it.
    fn install_config(&self, config: impl FnOnce() -> RecorderConfig) -> RecorderConfig {
        let mut current = self.config.write();
        *current = config();
        let mut ring = self.shared.ring.lock();
        // Audio and video must share one clock epoch from this point on. Done
        // under the ring lock because the privacy gate compares packet stamps
        // with this clock.
        self.shared.reanchor_clock();
        ring.reset(current.buffer_seconds, current.bitrate_kbps);
        current.clone()
    }

    fn start_locked(&self, config: impl FnOnce() -> RecorderConfig) -> RResult<EngineStats> {
        if self.closing.load(Ordering::Acquire) {
            return Err(RecorderError::ShuttingDown);
        }
        if self.is_running() {
            return Err(RecorderError::AlreadyRunning);
        }
        let cfg = self.install_config(config);
        std::fs::create_dir_all(&cfg.output_dir)?;

        *self.shared.last_error.write() = None;
        self.shared.stop_requested.store(false, Ordering::Release);
        self.shared.running.store(true, Ordering::Release);
        *self.shared.frames.lock() = FrameTelemetry::new(Instant::now());
        *self.shared.started_at.lock() = Some(Instant::now());
        self.shared.set_state(EngineState::Starting);

        // Audio first: WASAPI needs a couple of hundred ms to spin up its
        // endpoint, and starting it early keeps A/V aligned from frame zero.
        if cfg.capture_system_audio || cfg.capture_microphone {
            // Fresh engine → clear the previous run's audio error (the thread
            // re-populates it if it still cannot capture).
            *self.audio_error.lock() = None;
            self.set_gains(&cfg);
            match crate::media::audio::AudioCapture::start(
                cfg.capture_system_audio,
                cfg.capture_microphone,
                Arc::clone(&self.game_gain),
                Arc::clone(&self.mic_gain),
                Arc::clone(&self.shared.ring),
                Arc::clone(&self.shared.generation),
                Arc::clone(&self.audio_error),
                self.shared.qpc_origin.load(Ordering::Acquire),
                self.shared.qpc_freq.load(Ordering::Acquire),
            ) {
                Ok(a) => *self.audio.lock() = Some(a),
                Err(e) => {
                    *self.audio_error.lock() =
                        Some(format!("audio thread could not start: {e}"));
                    log::warn!("[yascreenclipper::audio] disabled: {e}");
                }
            }
        } else {
            *self.audio_error.lock() = None;
        }

        let shared = Arc::clone(&self.shared);
        let fmt = Arc::clone(&self.video_format);
        let thread_cfg = cfg.clone();
        let game_gain = Arc::clone(&self.game_gain);
        let mic_gain = Arc::clone(&self.mic_gain);
        let handle = std::thread::Builder::new()
            .name("yascreenclipper-capture".into())
            .spawn(move || {
                // The capture thread must never be starved by the game, but it
                // must also never starve the game: "above normal" is the sweet
                // spot measured across NVENC/AMF/QSV on 6-16 core parts.
                set_thread_priority_above_normal();
                capture_thread_main(shared, thread_cfg, fmt, game_gain, mic_gain);
            })
            .map_err(|e| RecorderError::Other(format!("failed to spawn capture thread: {e}")))?;
        *self.worker.lock() = Some(handle);

        // Wait (bounded) for the pipeline to produce its first key frame.
        let deadline = Instant::now() + Duration::from_millis(2_000);
        while Instant::now() < deadline {
            if matches!(*self.shared.state.read(), EngineState::Buffering)
                || self.closing.load(Ordering::Acquire)
            {
                break;
            }
            if matches!(*self.shared.state.read(), EngineState::Error) {
                let msg = self
                    .shared
                    .last_error
                    .read()
                    .clone()
                    .unwrap_or_else(|| "unknown capture failure".into());
                self.stop_locked(None);
                return Err(RecorderError::Other(msg));
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        Ok(self.stats())
    }

    /// Returns `false` if a thread was still running at `deadline`.
    fn stop_locked(&self, deadline: Option<Instant>) -> bool {
        self.shared.stop_requested.store(true, Ordering::Release);
        let audio = self.audio.lock().take();
        let worker = self.worker.lock().take();
        let audio_done = audio.is_none_or(|a| a.stop(deadline));
        let worker_done = worker.is_none_or(|h| join_by(h, deadline));
        if !(audio_done && worker_done) {
            return false;
        }
        self.shared.running.store(false, Ordering::Release);
        self.shared.set_state(EngineState::Idle);
        self.shared.ring.lock().clear();
        true
    }

    /// Pushes the settings a running engine can follow: buffer length, mix
    /// balance and output folder. Everything else waits for the next start.
    pub fn apply_live(&self, config: impl FnOnce() -> RecorderConfig) {
        let mut current = self.config.write();
        let next = config();
        current.buffer_seconds = next.buffer_seconds;
        current.game_volume = next.game_volume;
        current.mic_volume = next.mic_volume;
        current.output_dir = next.output_dir;
        self.set_gains(&current);
        // The bitrate stays the running encoder's own: `next` may already hold
        // one that only applies after a restart.
        self.shared
            .ring
            .lock()
            .set_window(current.buffer_seconds, current.bitrate_kbps);
    }

    /// Live mix balance. Volumes are 0-100; the audio thread works in permille
    /// and picks new gains up on its next loop.
    fn set_gains(&self, cfg: &RecorderConfig) {
        self.game_gain
            .store(cfg.game_volume.min(100) * 10, Ordering::Release);
        self.mic_gain
            .store(cfg.mic_volume.min(100) * 10, Ordering::Release);
    }

    /// Routes Alt+C flushes into `output_dir/<sub>/` (per-game folders). The
    /// commands layer recomputes this on every save, so it can never go stale.
    pub fn set_output_subfolder(&self, sub: Option<String>) {
        self.config.write().output_subfolder = sub;
    }

    /// Privacy mode: when `gate` turns on, the ring history is dropped and
    /// neither video nor audio is stored until it turns off again. Capture then
    /// resumes from a clean slate (the next frame is forced to a key frame).
    ///
    /// Works on a stopped engine too: the gate survives a start, so setting it
    /// first means nothing is ever stored.
    pub fn set_privacy_gate(&self, gate: bool) {
        let mut ring = self.shared.ring.lock();
        ring.set_gated(gate, self.shared.now_hns());
        // Still under the ring lock, so the flag and the ring cannot disagree.
        self.shared.privacy_gate.store(gate, Ordering::Release);
    }

    pub fn is_privacy_gated(&self) -> bool {
        self.shared.privacy_gate.load(Ordering::Acquire)
    }

    pub fn simulate_device_loss(&self) {
        self.shared.force_device_reset.store(true, Ordering::Release);
    }

    /// The Alt+C path. Target: < 50 ms wall clock for a 60 s 1080p60 buffer.
    pub fn flush_to_disk(&self, max_seconds: Option<f32>) -> RResult<ClipWriteResult> {
        if !self.is_running() {
            return Err(RecorderError::NotRunning);
        }
        let _flushing = FlushFlag::raise(&self.shared.flushing);
        let t0 = Instant::now();
        let cfg = self.config.read().clone();

        // --- critical section: pointer-copy snapshot only ---------------
        let (video, audio) = {
            let ring = self.shared.ring.lock();
            if ring.video_frames() == 0 {
                return Err(RecorderError::EmptyBuffer);
            }
            ring.snapshot(max_seconds)
        };
        // ----------------------------------------------------------------
        let snapshot = elapsed_ms(t0);

        let header = self
            .video_format
            .lock()
            .clone()
            .ok_or_else(|| RecorderError::Other("encoder header not ready yet".into()))?;

        let file_name =
            crate::media::library::clip_file_name(chrono::Local::now().naive_local());
        let out_dir = match &cfg.output_subfolder {
            Some(sub) => cfg.output_dir.join(sub),
            None => cfg.output_dir.clone(),
        };
        let path = out_dir.join(&file_name);
        std::fs::create_dir_all(&out_dir)?;

        let duration_hns = match (video.first(), video.last()) {
            (Some(a), Some(b)) => (b.pts_hns + b.duration_hns - a.pts_hns).max(0),
            _ => 0,
        };

        let has_audio = !audio.is_empty();
        let timing = FlushTiming {
            snapshot,
            ..mux_packets_to_mp4(&path, &header, &video, &audio)?
        };

        let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

        Ok(ClipWriteResult {
            path: path.to_string_lossy().to_string(),
            file_name,
            duration_seconds: duration_hns as f32 / HNS_PER_SECOND as f32,
            size_bytes,
            flush_ms: elapsed_ms(t0),
            timing,
            width: header.width,
            height: header.height,
            fps: cfg.target_fps,
            has_audio,
        })
    }
}

impl Default for CaptureEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        if self.is_running() {
            self.stop();
        }
    }
}

// ===========================================================================
//                        WINDOWS IMPLEMENTATION
// ===========================================================================

#[cfg(windows)]
mod win {
    use super::*;
    use std::mem::ManuallyDrop;
    use windows::core::{Interface, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{E_NOTIMPL, HANDLE, HMODULE, TRUE};
    use windows::Win32::Graphics::Direct3D::{
        D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use windows::Win32::System::Performance::QueryPerformanceCounter;
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };

    pub(super) fn hr(e: windows::core::Error) -> RecorderError {
        RecorderError::Win(format!("{} (0x{:08X})", e.message(), e.code().0 as u32))
    }

    /// `E_UNEXPECTED` (`0x8000FFFF`). Some hardware MFTs return this instead of
    /// `MF_E_TRANSFORM_NEED_MORE_INPUT` when `ProcessOutput` is called without
    /// a matching `METransformHaveOutput` event. It is not fatal — it means
    /// "nothing to give you right now".
    const E_UNEXPECTED: windows::core::HRESULT = windows::core::HRESULT(0x8000_FFFFu32 as i32);

    /// DuplicateOutput may report the sRGB variant in `ModeDesc` while handing
    /// back a plain UNORM surface (or vice versa). They are the same surface for
    /// our purposes.
    fn same_surface_format(a: DXGI_FORMAT, b: DXGI_FORMAT) -> bool {
        a == b
            || matches!(
                (a, b),
                (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB)
                    | (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_B8G8R8A8_UNORM)
            )
    }

    /// The four HRESULTs that mean "throw everything away and start over".
    pub(super) fn is_device_lost(e: &windows::core::Error) -> bool {
        let c = e.code();
        c == DXGI_ERROR_DEVICE_REMOVED
            || c == DXGI_ERROR_DEVICE_RESET
            || c == DXGI_ERROR_ACCESS_LOST
            || c == DXGI_ERROR_DEVICE_HUNG
            || c == DXGI_ERROR_DRIVER_INTERNAL_ERROR
    }

    // -------------------------------------------------------------- clock
    pub(super) struct QpcClock {
        freq: i64,
        origin: i64,
    }

    impl QpcClock {
        /// Builds the clock from the epoch the whole engine shares (set when
        /// the engine was armed). Audio capture is handed the same origin, so
        /// both timelines start at zero at the same instant.
        pub fn from_shared(origin: i64, freq: i64) -> Self {
            Self {
                freq: if freq <= 0 { HNS_PER_SECOND } else { freq },
                origin,
            }
        }

        /// Converts a raw QPC stamp (as handed out by DXGI/WASAPI) into engine
        /// time. Both A and V use this, which is what kills drift.
        pub fn to_hns(&self, qpc: i64) -> i64 {
            ((qpc - self.origin) as i128 * HNS_PER_SECOND as i128 / self.freq as i128) as i64
        }

        pub fn now_hns(&self) -> i64 {
            let mut now = 0i64;
            unsafe {
                let _ = QueryPerformanceCounter(&mut now);
            }
            self.to_hns(now)
        }
    }

    // ------------------------------------------------------- MF lifecycle
    pub(super) struct MfSession;

    impl MfSession {
        pub fn new() -> RResult<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(hr)?;
            }
            Ok(Self)
        }
    }

    impl Drop for MfSession {
        fn drop(&mut self) {
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
        }
    }

    // ----------------------------------------------------- D3D11 + DXGI
    pub(super) struct GraphicsStack {
        pub device: ID3D11Device,
        pub context: ID3D11DeviceContext,
        pub duplication: IDXGIOutputDuplication,
        pub adapter_name: String,
        pub vram_mb: u64,
        pub src_width: u32,
        pub src_height: u32,
    }

    impl GraphicsStack {
        pub fn create(monitor_index: u32) -> RResult<Self> {
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(hr)?;

                // Walk adapters/outputs to find the requested monitor. Index is
                // flattened across adapters so a 2-GPU laptop behaves sanely.
                let mut flat = 0u32;
                let mut adapter_idx = 0u32;
                loop {
                    let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_idx) {
                        Ok(a) => a,
                        Err(_) => break,
                    };
                    let adesc = adapter.GetDesc1().map_err(hr)?;

                    // Skip the Microsoft Basic Render Driver.
                    if (adesc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        adapter_idx += 1;
                        continue;
                    }

                    let mut output_idx = 0u32;
                    loop {
                        let output: IDXGIOutput = match adapter.EnumOutputs(output_idx) {
                            Ok(o) => o,
                            Err(_) => break,
                        };
                        if flat == monitor_index {
                            return Self::build(&adapter, &adesc, &output);
                        }
                        flat += 1;
                        output_idx += 1;
                    }
                    adapter_idx += 1;
                }
                Err(RecorderError::NoSuchMonitor(monitor_index))
            }
        }

        unsafe fn build(
            adapter: &IDXGIAdapter1,
            adesc: &DXGI_ADAPTER_DESC1,
            output: &IDXGIOutput,
        ) -> RResult<Self> {
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut level = D3D_FEATURE_LEVEL::default();

            D3D11CreateDevice(
                adapter,
                // Must be UNKNOWN when an adapter is supplied.
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut level),
                Some(&mut context),
            )
            .map_err(hr)?;

            let device = device.ok_or_else(|| RecorderError::Other("no d3d11 device".into()))?;
            let context = context.ok_or_else(|| RecorderError::Other("no d3d11 context".into()))?;

            // Desktop Duplication + MF both call into the device from several
            // threads; without this the driver will happily corrupt itself.
            let mt: ID3D11Multithread = device.cast().map_err(hr)?;
            let _ = mt.SetMultithreadProtected(TRUE);

            let output1: IDXGIOutput1 = output.cast().map_err(hr)?;
            let duplication = output1.DuplicateOutput(&device).map_err(|e| {
                if e.code() == DXGI_ERROR_UNSUPPORTED {
                    RecorderError::Other(
                        "Desktop Duplication is unavailable on this output (hybrid-GPU: run YAScreenClipper on the GPU driving the display)".into(),
                    )
                } else {
                    hr(e)
                }
            })?;

            let desc = duplication.GetDesc();

            let adapter_name = String::from_utf16_lossy(
                &adesc.Description[..adesc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(adesc.Description.len())],
            );

            let _ = adapter; // adapter kept alive through `device`

            Ok(Self {
                src_width: desc.ModeDesc.Width,
                src_height: desc.ModeDesc.Height,
                device,
                context,
                duplication,
                adapter_name,
                vram_mb: (adesc.DedicatedVideoMemory / (1024 * 1024)) as u64,
            })
        }

        /// Re-arms Desktop Duplication after another process took the lock
        /// (full-screen mode switch, UAC prompt, Ctrl+Alt+Del, driver TDR...).
        pub fn reacquire_duplication(&mut self, monitor_index: u32) -> RResult<()> {
            let rebuilt = Self::create(monitor_index)?;
            *self = rebuilt;
            Ok(())
        }
    }

    // ------------------------------------------------- what the encoder reads
    /// The most NV12 textures one converter makes. Most encoders hold one or two
    /// frames; one that holds this many has fallen behind, and more textures
    /// would only add delay.
    const MAX_PICTURES: usize = 8;

    /// A converted frame.
    ///
    /// Encoders go on reading a texture after `ProcessInput` has returned, so it
    /// must not be written to again before they have released every sample made
    /// from it.
    pub(super) struct Picture {
        texture: ID3D11Texture2D,
        view: ID3D11VideoProcessorOutputView,
        /// Samples the encoder still holds.
        in_use: Arc<AtomicU32>,
    }

    impl Picture {
        fn new(
            device: &ID3D11Device,
            vdevice: &ID3D11VideoDevice,
            enumerator: &ID3D11VideoProcessorEnumerator,
            width: u32,
            height: u32,
        ) -> RResult<Self> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            let mut view: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut texture))
                    .map_err(hr)?;
                let texture =
                    texture.ok_or_else(|| RecorderError::Other("no nv12 texture".into()))?;
                vdevice
                    .CreateVideoProcessorOutputView(
                        &texture,
                        enumerator,
                        &view_desc,
                        Some(&mut view),
                    )
                    .map_err(hr)?;
                Ok(Self {
                    texture,
                    view: view.ok_or_else(|| RecorderError::Other("no vp output view".into()))?,
                    in_use: Arc::new(AtomicU32::new(0)),
                })
            }
        }

        fn is_free(&self) -> bool {
            self.in_use.load(Ordering::Acquire) == 0
        }

        /// A sample that keeps this picture from being overwritten for as long
        /// as anyone holds it.
        fn sample(&self) -> RResult<IMFSample> {
            let sample = tracked_sample(&self.in_use)?;
            unsafe {
                let buffer =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.texture, 0, false)
                        .map_err(hr)?;
                // 2D buffers report their length lazily; the MFT needs it set.
                if let Ok(b2d) = buffer.cast::<IMF2DBuffer>() {
                    if let Ok(len) = b2d.GetContiguousLength() {
                        let _ = buffer.SetCurrentLength(len);
                    }
                }
                sample.AddBuffer(&buffer).map_err(hr)?;
                Ok(sample)
            }
        }
    }

    /// An empty sample that counts in `in_use` until its last reference is gone.
    pub(super) fn tracked_sample(in_use: &Arc<AtomicU32>) -> RResult<IMFSample> {
        unsafe {
            let sample = MFCreateTrackedSample().map_err(hr)?;
            in_use.fetch_add(1, Ordering::AcqRel);
            let released: IMFAsyncCallback = SampleReleased(Arc::clone(in_use)).into();
            if let Err(e) = sample.SetAllocator(&released, None::<&windows::core::IUnknown>) {
                in_use.fetch_sub(1, Ordering::AcqRel);
                return Err(hr(e));
            }
            sample.cast().map_err(hr)
        }
    }

    /// Media Foundation calls this once the last reference to a tracked sample
    /// is gone, on whichever thread that happens.
    #[windows::core::implement(IMFAsyncCallback)]
    struct SampleReleased(Arc<AtomicU32>);

    impl IMFAsyncCallback_Impl for SampleReleased_Impl {
        fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Invoke(&self, _result: Option<&IMFAsyncResult>) -> windows::core::Result<()> {
            self.0.fetch_sub(1, Ordering::AcqRel);
            Ok(())
        }
    }

    // --------------------------------------------- BGRA ➜ NV12 on the GPU
    pub(super) struct ColorConverter {
        device: ID3D11Device,
        vdevice: ID3D11VideoDevice,
        vcontext: ID3D11VideoContext,
        processor: ID3D11VideoProcessor,
        enumerator: ID3D11VideoProcessorEnumerator,
        /// Made as the encoder needs them, up to [`MAX_PICTURES`].
        pictures: Vec<Picture>,
        /// The one converted last.
        latest: Option<usize>,
        /// Set when the surface format cannot be read by the processor and has
        /// to be copied to BGRA8 first.
        pre: Option<FloatToBgra>,
        src_w: u32,
        src_h: u32,
        src_format: DXGI_FORMAT,
        dst_w: u32,
        dst_h: u32,
    }

    impl ColorConverter {
        pub fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            src_w: u32,
            src_h: u32,
            src_format: DXGI_FORMAT,
            dst_w: u32,
            dst_h: u32,
            fps: u32,
        ) -> RResult<Self> {
            unsafe {
                let vdevice: ID3D11VideoDevice = device.cast().map_err(hr)?;
                let vcontext: ID3D11VideoContext = context.cast().map_err(hr)?;

                // `src_format` is the format of the frame that actually arrived,
                // not the mode description — the two can disagree.
                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                    InputWidth: src_w,
                    InputHeight: src_h,
                    OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                    OutputWidth: dst_w,
                    OutputHeight: dst_h,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };

                let enumerator = vdevice
                    .CreateVideoProcessorEnumerator(&content_desc)
                    .map_err(hr)?;

                // The processor has to be able to *read* the desktop surface.
                // Some GPUs accept 16-bit float only as an output format; those
                // frames are copied to BGRA8 first, which every video processor
                // can read.
                let supports_input = |fmt: DXGI_FORMAT| -> RResult<bool> {
                    let support = enumerator.CheckVideoProcessorFormat(fmt).map_err(hr)?;
                    Ok(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 != 0)
                };

                let pre = if supports_input(src_format)? {
                    None
                } else if src_format == DXGI_FORMAT_R16G16B16A16_FLOAT
                    && supports_input(DXGI_FORMAT_B8G8R8A8_UNORM)?
                {
                    // The duplication surface is linear scRGB in this case.
                    Some(FloatToBgra::new(device, context, src_w, src_h, true)?)
                } else {
                    return Err(RecorderError::Other(format!(
                        "the GPU video processor cannot read {src_format:?} \
                         (HDR desktop? disable HDR or use the GPU that drives the display)"
                    )));
                };

                let processor = vdevice
                    .CreateVideoProcessor(&enumerator, 0)
                    .map_err(hr)?;

                // Game capture is full-range RGB going to limited-range NV12;
                // getting this wrong is the classic "washed out clip" bug.
                // Bitfield layout: Usage:1, RGB_Range:1, YCbCr_Matrix:1,
                // YCbCr_xvYCC:1, Nominal_Range:2.
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    // Usage = playback, RGB_Range = full (0-255).
                    _bitfield: 0x0000_0002,
                };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    // Usage = playback, YCbCr_Matrix = BT.709, Nominal_Range =
                    // 16-235 (limited).
                    _bitfield: 0x0000_0014,
                };
                vcontext.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                vcontext.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
                vcontext.VideoProcessorSetStreamFrameFormat(
                    &processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                // Disable driver auto-processing and edge enhancement / noise
                // reduction filters so GPU drivers (especially AMD/Intel) do
                // not inject artificial sharpening or ringing into the frame.
                vcontext.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
                if enumerator.GetVideoProcessorCaps(&mut caps).is_ok() {
                    if caps.FilterCaps & D3D11_VIDEO_PROCESSOR_FILTER_CAPS_EDGE_ENHANCEMENT.0 as u32
                        != 0
                    {
                        vcontext.VideoProcessorSetStreamFilter(
                            &processor,
                            0,
                            D3D11_VIDEO_PROCESSOR_FILTER_EDGE_ENHANCEMENT,
                            false,
                            0,
                        );
                    }
                    if caps.FilterCaps & D3D11_VIDEO_PROCESSOR_FILTER_CAPS_NOISE_REDUCTION.0 as u32
                        != 0
                    {
                        vcontext.VideoProcessorSetStreamFilter(
                            &processor,
                            0,
                            D3D11_VIDEO_PROCESSOR_FILTER_NOISE_REDUCTION,
                            false,
                            0,
                        );
                    }
                }

                // Made here so that a GPU that cannot do it fails right away.
                let first = Picture::new(device, &vdevice, &enumerator, dst_w, dst_h)?;

                Ok(Self {
                    device: device.clone(),
                    vdevice,
                    vcontext,
                    processor,
                    enumerator,
                    pictures: vec![first],
                    latest: None,
                    pre,
                    src_w,
                    src_h,
                    src_format,
                    dst_w,
                    dst_h,
                })
            }
        }

        /// True when this converter can handle `src` without being rebuilt.
        pub fn accepts(&self, src: &ID3D11Texture2D) -> bool {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { src.GetDesc(&mut d) };
            d.Width == self.src_w
                && d.Height == self.src_h
                && same_surface_format(d.Format, self.src_format)
        }

        /// Whether there is a texture to convert into. If not, the encoder is
        /// still reading all of them.
        pub fn can_convert(&self) -> bool {
            self.pictures.len() < MAX_PICTURES || self.pictures.iter().any(Picture::is_free)
        }

        /// The last converted picture. Submitting it again is fine: the encoder
        /// only reads it.
        pub fn latest(&self) -> Option<&Picture> {
            self.pictures.get(self.latest?)
        }

        /// Makes [`Self::latest`] wait for the next conversion.
        pub fn forget_latest(&mut self) {
            self.latest = None;
        }

        fn free_picture(&mut self) -> RResult<usize> {
            if let Some(free) = self.pictures.iter().position(Picture::is_free) {
                return Ok(free);
            }
            self.pictures.push(Picture::new(
                &self.device,
                &self.vdevice,
                &self.enumerator,
                self.dst_w,
                self.dst_h,
            )?);
            log::debug!(
                "[yascreenclipper] the encoder holds several frames; using {} textures",
                self.pictures.len()
            );
            Ok(self.pictures.len() - 1)
        }

        /// One `VideoProcessorBlt` = colour convert + scale + (optional) crop.
        /// The result is [`Self::latest`]. Check [`Self::can_convert`] first.
        pub fn convert(&mut self, src: &ID3D11Texture2D) -> RResult<()> {
            unsafe {
                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut src_desc);
                if src_desc.Width != self.src_w
                    || src_desc.Height != self.src_h
                    || !same_surface_format(src_desc.Format, self.src_format)
                {
                    // The desktop changed resolution/format without
                    // DuplicateOutput reporting a loss. The processor's input
                    // description is stale; the caller rebuilds the converter.
                    return Err(RecorderError::Other(format!(
                        "input changed: {}x{} {:?} -> {}x{} {:?}",
                        self.src_w,
                        self.src_h,
                        self.src_format,
                        src_desc.Width,
                        src_desc.Height,
                        src_desc.Format
                    )));
                }

                let target = self.free_picture()?;

                let input: &ID3D11Texture2D = match &self.pre {
                    Some(pre) => {
                        pre.run(src)?;
                        pre.texture()
                    }
                    None => src,
                };

                let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
                self.vdevice
                    .CreateVideoProcessorInputView(input, &self.enumerator, &ivd, Some(&mut in_view))
                    .map_err(hr)?;
                let in_view =
                    in_view.ok_or_else(|| RecorderError::Other("no vp input view".into()))?;

                let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: TRUE,
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    pInputSurface: ManuallyDrop::new(Some(in_view)),
                    ..Default::default()
                }];

                let converted = self.vcontext.VideoProcessorBlt(
                    &self.processor,
                    &self.pictures[target].view,
                    0,
                    &streams,
                );
                // The struct does not release the view by itself, and a view
                // left behind keeps its texture alive.
                ManuallyDrop::drop(&mut streams[0].pInputSurface);

                converted.map_err(|e| {
                    RecorderError::Win(format!(
                        "{} (0x{:08X}) [{}x{} {:?} -> {}x{} NV12]",
                        e.message(),
                        e.code().0 as u32,
                        src_desc.Width,
                        src_desc.Height,
                        src_desc.Format,
                        self.dst_w,
                        self.dst_h
                    ))
                })?;
                self.latest = Some(target);
                Ok(())
            }
        }
    }

    // ------------------------------------- FP16 desktop ➜ BGRA8 (shader copy)
    //
    // Desktop Duplication hands back `R16G16B16A16_FLOAT` whenever the desktop
    // is composited in 16-bit float — HDR, Windows 11 Auto Color Management, or
    // a 10-bit output. That format is *output-only* on the video processor on
    // several GPUs (verified on NVIDIA: `CheckVideoProcessorFormat` reports
    // OUTPUT without INPUT, and creating an input view fails with E_INVALIDARG),
    // so the BGRA ➜ NV12 path cannot read the surface directly.
    //
    // One full-screen pass converts the frame to BGRA8, after which the normal
    // video-processor pipeline works unchanged. The desktop payload is linear
    // scRGB, so the pass applies the sRGB transfer function on the way out.
    pub(super) struct FloatToBgra {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        sampler: ID3D11SamplerState,
        target: ID3D11Texture2D,
        rtv: ID3D11RenderTargetView,
        width: u32,
        height: u32,
    }

    const COPY_HLSL: &str = r#"
#if APPLY_SRGB
float3 encode(float3 c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}
#else
float3 encode(float3 c) { return saturate(c); }
#endif

Texture2D<float4> Src : register(t0);
SamplerState Samp : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

// Full-screen triangle: no vertex buffer, no index buffer.
VSOut VSMain(uint id : SV_VertexID) {
    float2 uv = float2((id << 1) & 2, id & 2);
    VSOut o;
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

float4 PSMain(VSOut i) : SV_Target {
    float4 c = Src.SampleLevel(Samp, i.uv, 0);
    return float4(encode(c.rgb), 1.0);
}
"#;

    fn compile_shader(source: &str, entry: &str, target: &str) -> RResult<Vec<u8>> {
        use windows::Win32::Graphics::Direct3D::Fxc::{
            D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3,
        };
        use windows::Win32::Graphics::Direct3D::{ID3DBlob, ID3DInclude};

        let entry_c = std::ffi::CString::new(entry)
            .map_err(|e| RecorderError::Other(format!("shader entry: {e}")))?;
        let target_c = std::ffi::CString::new(target)
            .map_err(|e| RecorderError::Other(format!("shader target: {e}")))?;

        unsafe {
            let mut code: Option<ID3DBlob> = None;
            let mut errors: Option<ID3DBlob> = None;
            let result = D3DCompile(
                source.as_ptr() as *const core::ffi::c_void,
                source.len(),
                windows::core::PCSTR(c"yascreenclipper".as_ptr() as *const u8),
                None,
                None::<&ID3DInclude>,
                windows::core::PCSTR(entry_c.as_ptr() as *const u8),
                windows::core::PCSTR(target_c.as_ptr() as *const u8),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut code,
                Some(&mut errors),
            );
            if let Err(e) = result {
                let detail = errors
                    .as_ref()
                    .map(|blob| {
                        let bytes = std::slice::from_raw_parts(
                            blob.GetBufferPointer() as *const u8,
                            blob.GetBufferSize(),
                        );
                        String::from_utf8_lossy(bytes).into_owned()
                    })
                    .unwrap_or_default();
                return Err(RecorderError::Other(format!(
                    "shader compile ({entry}): {e}: {}",
                    detail.trim()
                )));
            }
            let code = code.ok_or_else(|| RecorderError::Other("no shader bytecode".into()))?;
            Ok(std::slice::from_raw_parts(
                code.GetBufferPointer() as *const u8,
                code.GetBufferSize(),
            )
            .to_vec())
        }
    }

    impl FloatToBgra {
        pub fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            width: u32,
            height: u32,
            apply_srgb: bool,
        ) -> RResult<Self> {
            unsafe {
                let source = format!("#define APPLY_SRGB {}\n{COPY_HLSL}", u8::from(apply_srgb));
                let vs_code = compile_shader(&source, "VSMain", "vs_5_0")?;
                let ps_code = compile_shader(&source, "PSMain", "ps_5_0")?;

                let mut vs: Option<ID3D11VertexShader> = None;
                device
                    .CreateVertexShader(&vs_code, None::<&ID3D11ClassLinkage>, Some(&mut vs))
                    .map_err(hr)?;
                let vs = vs.ok_or_else(|| RecorderError::Other("no vertex shader".into()))?;

                let mut ps: Option<ID3D11PixelShader> = None;
                device
                    .CreatePixelShader(&ps_code, None::<&ID3D11ClassLinkage>, Some(&mut ps))
                    .map_err(hr)?;
                let ps = ps.ok_or_else(|| RecorderError::Other("no pixel shader".into()))?;

                let samp_desc = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MinLOD: 0.0,
                    MaxLOD: D3D11_FLOAT32_MAX,
                    ..Default::default()
                };
                let mut sampler: Option<ID3D11SamplerState> = None;
                device
                    .CreateSamplerState(&samp_desc, Some(&mut sampler))
                    .map_err(hr)?;
                let sampler =
                    sampler.ok_or_else(|| RecorderError::Other("no sampler state".into()))?;

                let target_desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut target: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&target_desc, None, Some(&mut target))
                    .map_err(hr)?;
                let target =
                    target.ok_or_else(|| RecorderError::Other("no copy texture".into()))?;

                let mut rtv: Option<ID3D11RenderTargetView> = None;
                device
                    .CreateRenderTargetView(&target, None, Some(&mut rtv))
                    .map_err(hr)?;
                let rtv = rtv.ok_or_else(|| RecorderError::Other("no render target".into()))?;

                Ok(Self {
                    device: device.clone(),
                    context: context.clone(),
                    vs,
                    ps,
                    sampler,
                    target,
                    rtv,
                    width,
                    height,
                })
            }
        }

        pub fn texture(&self) -> &ID3D11Texture2D {
            &self.target
        }

        pub fn run(&self, src: &ID3D11Texture2D) -> RResult<()> {
            unsafe {
                let mut srv: Option<ID3D11ShaderResourceView> = None;
                self.device
                    .CreateShaderResourceView(src, None, Some(&mut srv))
                    .map_err(hr)?;
                let srv =
                    srv.ok_or_else(|| RecorderError::Other("no source view".into()))?;

                self.context.OMSetRenderTargets(
                    Some(&[Some(self.rtv.clone())]),
                    None::<&ID3D11DepthStencilView>,
                );
                self.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: self.width as f32,
                    Height: self.height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                self.context.VSSetShader(&self.vs, None);
                self.context.PSSetShader(&self.ps, None);
                self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
                self.context
                    .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                self.context.Draw(3, 0);

                // Unbind: the video processor reads this texture next, and an
                // active render-target binding would be a read/write hazard.
                self.context.PSSetShaderResources(0, Some(&[None]));
                self.context.OMSetRenderTargets(
                    None::<&[Option<ID3D11RenderTargetView>]>,
                    None::<&ID3D11DepthStencilView>,
                );
            }
            Ok(())
        }
    }

    // ------------------------------------------------ hardware H.264 MFT
    pub(super) struct HardwareEncoder {
        transform: IMFTransform,
        /// Set for asynchronous encoders, which every hardware encoder is. They
        /// say when they want a frame and when they have a packet.
        events: Option<IMFMediaEventGenerator>,
        ledger: EventLedger,
        _dxgi_manager: IMFDXGIDeviceManager,
        pub info: EncoderInfo,
        pub header: VideoFormatHeader,
        width: u32,
        height: u32,
        fps: u32,
    }

    impl HardwareEncoder {
        pub fn create(
            device: &ID3D11Device,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_kbps: u32,
            codec: Codec,
            rate_control: RateControl,
            gop_seconds: u32,
            quality_level: u32,
            adapter_name: &str,
            vram_mb: u64,
        ) -> RResult<Self> {
            unsafe {
                let subtype = match codec {
                    Codec::H264 => MFVideoFormat_H264,
                    Codec::Hevc => MFVideoFormat_HEVC,
                };

                // 1. Enumerate hardware encoders, preferring the vendor MFT that
                //    lives on the same adapter as our D3D device.
                let in_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: MFVideoFormat_NV12,
                };
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: subtype,
                };

                let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count: u32 = 0;
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                    Some(&in_info),
                    Some(&out_info),
                    &mut activates,
                    &mut count,
                )
                .map_err(hr)?;

                let mut chosen: Option<(IMFActivate, String)> = None;
                if count > 0 && !activates.is_null() {
                    let slice = std::slice::from_raw_parts_mut(activates, count as usize);
                    // Taken out of the array, because freeing the array does
                    // not release what is in it.
                    for act in slice.iter_mut().filter_map(Option::take) {
                        let mut name = PWSTR::null();
                        let mut len = 0u32;
                        let friendly = if act
                            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len)
                            .is_ok()
                        {
                            let s = name.to_string().unwrap_or_default();
                            windows::Win32::System::Com::CoTaskMemFree(Some(
                                name.0 as *const std::ffi::c_void,
                            ));
                            s
                        } else {
                            "Hardware Encoder".to_string()
                        };
                        if chosen.is_none() {
                            chosen = Some((act, friendly));
                        }
                    }
                    windows::Win32::System::Com::CoTaskMemFree(Some(
                        activates as *const std::ffi::c_void,
                    ));
                }

                // 2. Software fallback keeps YAScreenClipper usable on old iGPUs; it is
                //    clearly reported to the UI so the user knows why the CPU is busy.
                let (transform, friendly, hardware) = match chosen {
                    Some((act, name)) => {
                        let t: IMFTransform = act.ActivateObject().map_err(hr)?;
                        (t, name, true)
                    }
                    None => {
                        let t: IMFTransform = windows::Win32::System::Com::CoCreateInstance(
                            &CLSID_MSH264EncoderMFT,
                            None,
                            windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
                        )
                        .map_err(|_| RecorderError::NoEncoder)?;
                        (t, "Microsoft H.264 Encoder MFT".to_string(), false)
                    }
                };

                // 3. Async unlock + low latency BEFORE any type negotiation.
                let attrs = transform.GetAttributes().ok();
                let mut async_mode = false;
                if let Some(a) = attrs.as_ref() {
                    if a.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1 {
                        a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(hr)?;
                        async_mode = true;
                    }
                    let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
                    // Never let the MFT hold more than 1 frame: latency > memory.
                    let _ = a.SetUINT32(&MF_SA_D3D11_AWARE, 1);
                }

                // 4. Bind our D3D11 device so the MFT reads the NV12 texture in
                //    place (true zero-copy; no staging, no PCIe round trip).
                let mut reset_token = 0u32;
                let mut manager: Option<IMFDXGIDeviceManager> = None;
                MFCreateDXGIDeviceManager(&mut reset_token, &mut manager).map_err(hr)?;
                let manager =
                    manager.ok_or_else(|| RecorderError::Other("no dxgi manager".into()))?;
                manager.ResetDevice(device, reset_token).map_err(hr)?;
                transform
                    .ProcessMessage(
                        MFT_MESSAGE_SET_D3D_MANAGER,
                        manager.as_raw() as usize,
                    )
                    .map_err(hr)?;

                // 5. Output type first - that is the MFT contract.
                let out_type = MFCreateMediaType().map_err(hr)?;
                out_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(hr)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(hr)?;
                out_type
                    .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000)
                    .map_err(hr)?;
                out_type
                    .SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    )
                    .map_err(hr)?;
                set_attr_size(&out_type, &MF_MT_FRAME_SIZE, width, height)?;
                set_attr_ratio(&out_type, &MF_MT_FRAME_RATE, fps, 1)?;
                set_attr_ratio(&out_type, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
                if codec == Codec::H264 {
                    out_type
                        .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)
                        .map_err(hr)?;
                }
                // Key-frame cadence: longer GOPs compress better, but a flush
                // always starts on a key frame, so the clip can begin up to
                // `gop_seconds` after the requested window start.
                let gop_frames = fps.saturating_mul(gop_seconds.clamp(1, 10)).max(1);
                let _ = out_type.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, gop_frames);
                transform.SetOutputType(0, &out_type, 0).map_err(hr)?;

                // 6. Input type: NV12 straight from the video processor.
                let in_type = MFCreateMediaType().map_err(hr)?;
                in_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(hr)?;
                in_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                    .map_err(hr)?;
                in_type
                    .SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    )
                    .map_err(hr)?;
                set_attr_size(&in_type, &MF_MT_FRAME_SIZE, width, height)?;
                set_attr_ratio(&in_type, &MF_MT_FRAME_RATE, fps, 1)?;
                set_attr_ratio(&in_type, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
                transform.SetInputType(0, &in_type, 0).map_err(hr)?;

                // 7. Rate control. CBR keeps VBV predictable (and therefore the
                //    ring buffer's memory ceiling); VBR and CQ trade some of that
                //    predictability for image quality at the same bitrate.
                if let Ok(codec_api) = transform.cast::<ICodecAPI>() {
                    let _ = set_codec_u32(
                        &codec_api,
                        &CODECAPI_AVEncCommonRateControlMode,
                        rate_control.codec_mode(),
                    );
                    let _ = set_codec_u32(
                        &codec_api,
                        &CODECAPI_AVEncCommonMeanBitRate,
                        bitrate_kbps * 1000,
                    );
                    if rate_control == RateControl::Quality {
                        // `CODECAPI_AVEncCommonQuality` is the CQ target: higher
                        // is better/slower. Without it CQ would use the driver's
                        // own default and ignore the user's choice.
                        let _ = set_codec_u32(
                            &codec_api,
                            &CODECAPI_AVEncCommonQuality,
                            quality_level.clamp(1, 100),
                        );
                    }
                    let _ = set_codec_u32(&codec_api, &CODECAPI_AVEncCommonLowLatency, 1);
                    let _ = set_codec_u32(&codec_api, &CODECAPI_AVEncMPVGOPSize, gop_frames);
                    let _ = set_codec_u32(&codec_api, &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
                }

                let events: Option<IMFMediaEventGenerator> = if async_mode {
                    Some(transform.cast().map_err(hr)?)
                } else {
                    None
                };

                transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                    .map_err(hr)?;
                transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(hr)?;

                // Grab SPS/PPS for the muxer (present after type negotiation).
                let negotiated = transform.GetOutputCurrentType(0).map_err(hr)?;
                let mut sequence_header = Vec::new();
                if let Ok(size) = negotiated.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    if size > 0 {
                        sequence_header.resize(size as usize, 0u8);
                        let _ = negotiated
                            .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut sequence_header, None);
                    }
                }

                let vendor = if hardware {
                    EncoderVendor::from_friendly_name(&friendly)
                } else {
                    EncoderVendor::MediaFoundationSoftware
                };

                Ok(Self {
                    transform,
                    events,
                    ledger: EventLedger::default(),
                    _dxgi_manager: manager,
                    info: EncoderInfo {
                        vendor,
                        friendly_name: friendly,
                        codec: codec.as_str().to_string(),
                        hardware,
                        adapter_name: adapter_name.to_string(),
                        dedicated_vram_mb: vram_mb,
                    },
                    header: VideoFormatHeader {
                        width,
                        height,
                        fps_num: fps,
                        fps_den: 1,
                        bitrate: bitrate_kbps * 1000,
                        profile: eAVEncH264VProfile_High.0 as u32,
                        codec: if codec == Codec::H264 { 0 } else { 1 },
                        sequence_header,
                    },
                    width,
                    height,
                    fps,
                })
            }
        }

        /// Offers one picture to the encoder and returns whether it took it. If
        /// it isn't ready, waits up to `patience` for it. Packets that are
        /// finished in the meantime go to `sink`.
        ///
        /// `force_key` is used right after a device reset so the new generation
        /// always begins with an IDR.
        pub fn submit(
            &mut self,
            picture: &Picture,
            pts_hns: i64,
            duration_hns: i64,
            force_key: bool,
            patience: Duration,
            sink: &mut impl FnMut(Vec<u8>, i64, i64, bool),
        ) -> RResult<bool> {
            if !self.wait_until_ready(patience, sink)? {
                return Ok(false);
            }
            let sample = picture.sample()?;
            unsafe {
                sample.SetSampleTime(pts_hns).map_err(hr)?;
                sample.SetSampleDuration(duration_hns).map_err(hr)?;
                if force_key {
                    let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                }

                self.ledger.take_input();
                match self.transform.ProcessInput(0, &sample, 0) {
                    Ok(()) => Ok(true),
                    Err(e) if e.code() == MF_E_NOTACCEPTING => Ok(false),
                    Err(e) => Err(hr(e)),
                }
            }
        }

        /// Whether the encoder wants a frame, waiting up to `patience` for it.
        fn wait_until_ready(
            &mut self,
            patience: Duration,
            sink: &mut impl FnMut(Vec<u8>, i64, i64, bool),
        ) -> RResult<bool> {
            if self.events.is_none() {
                return Ok(true);
            }
            let deadline = Instant::now() + patience;
            loop {
                self.read_events()?;
                match self.ledger.next_step() {
                    Next::Submit => return Ok(true),
                    Next::Collect => self.collect(sink)?,
                    Next::Wait if Instant::now() >= deadline => return Ok(false),
                    // `GetEvent` itself can only wait forever.
                    Next::Wait => std::thread::sleep(Duration::from_millis(1)),
                }
            }
        }

        /// Drains every ready access unit into `sink`.
        pub fn drain(
            &mut self,
            sink: &mut impl FnMut(Vec<u8>, i64, i64, bool),
        ) -> RResult<()> {
            if self.events.is_some() {
                self.read_events()?;
                return self.collect(sink);
            }
            while unsafe { self.process_output(sink)? } {}
            Ok(())
        }

        /// Collects the packets an asynchronous encoder has announced. Calling
        /// `ProcessOutput` without such an announcement makes some drivers
        /// (NVENC / AMF / QSV) return `E_UNEXPECTED`, which used to surface as
        /// "Catastrophic failure" in the log.
        fn collect(&mut self, sink: &mut impl FnMut(Vec<u8>, i64, i64, bool)) -> RResult<()> {
            while self.ledger.take_output() {
                if !unsafe { self.process_output(sink)? } {
                    break;
                }
            }
            Ok(())
        }

        /// Notes every event that has arrived so far. Never waits.
        fn read_events(&mut self) -> RResult<()> {
            let Some(events) = &self.events else {
                return Ok(());
            };
            loop {
                match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        let kind = unsafe { event.GetType() }.unwrap_or(0);
                        self.ledger.record(EncoderEvent::from_media_event(kind));
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(hr(e)),
                }
            }
        }

        /// Pulls at most one access unit.
        ///
        /// `Ok(true)` means a sample was delivered; `Ok(false)` means the MFT
        /// needs more input, renegotiated its output type, or handed back an
        /// empty buffer.
        unsafe fn process_output(
            &mut self,
            sink: &mut impl FnMut(Vec<u8>, i64, i64, bool),
        ) -> RResult<bool> {
            let mut status = 0u32;
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let result = self.transform.ProcessOutput(0, &mut out, &mut status);
            // Both are ours to release, whatever the result.
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match result {
                Ok(()) => {}
                // Some drivers return `E_UNEXPECTED` instead of
                // `MF_E_TRANSFORM_NEED_MORE_INPUT` when called without a
                // matching output event. Both mean "nothing right now".
                Err(e)
                    if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT
                        || e.code() == E_UNEXPECTED =>
                {
                    return Ok(false)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate_output()?;
                    return Ok(false);
                }
                Err(e) => return Err(hr(e)),
            }

            let Some(sample) = sample else {
                return Ok(false);
            };

            let pts = sample.GetSampleTime().unwrap_or(0);
            let dur = sample
                .GetSampleDuration()
                .unwrap_or(HNS_PER_SECOND / self.fps.max(1) as i64);
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;

            let buffer = sample.ConvertToContiguousBuffer().map_err(hr)?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            buffer
                .Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))
                .map_err(hr)?;
            let payload = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
            let _ = buffer.Unlock();

            sink(payload, pts, dur, keyframe);
            Ok(true)
        }

        unsafe fn renegotiate_output(&mut self) -> RResult<()> {
            let available = self.transform.GetOutputAvailableType(0, 0).map_err(hr)?;
            self.transform.SetOutputType(0, &available, 0).map_err(hr)?;
            if let Ok(size) = available.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                if size > 0 {
                    let mut hdr = vec![0u8; size as usize];
                    if available
                        .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut hdr, None)
                        .is_ok()
                    {
                        self.header.sequence_header = hdr;
                    }
                }
            }
            Ok(())
        }

        pub fn flush(&mut self) {
            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }

        pub fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }
    }

    impl Drop for HardwareEncoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
        }
    }

    // ------------------------------------------------------ MF attr helpers
    pub(super) fn set_attr_size(
        t: &IMFMediaType,
        key: &windows::core::GUID,
        w: u32,
        h: u32,
    ) -> RResult<()> {
        unsafe {
            t.SetUINT64(key, ((w as u64) << 32) | h as u64).map_err(hr)
        }
    }

    pub(super) fn set_attr_ratio(
        t: &IMFMediaType,
        key: &windows::core::GUID,
        num: u32,
        den: u32,
    ) -> RResult<()> {
        unsafe {
            t.SetUINT64(key, ((num as u64) << 32) | den as u64)
                .map_err(hr)
        }
    }

    unsafe fn set_codec_u32(
        api: &ICodecAPI,
        key: &windows::core::GUID,
        value: u32,
    ) -> windows::core::Result<()> {
        let v = windows::core::VARIANT::from(value);
        api.SetValue(key, &v)
    }

    // ------------------------------------------------------------- muxing
    /// Remuxes ring-buffer packets into a fragmented-friendly MP4 with a
    /// pass-through sink writer (no re-encode, ~1 GB/s effective throughput).
    ///
    /// Leaves [`FlushTiming::snapshot`] to the caller.
    pub(super) fn mux(
        path: &Path,
        header: &VideoFormatHeader,
        video: &[EncodedPacket],
        audio: &[EncodedPacket],
    ) -> RResult<FlushTiming> {
        let write_start = Instant::now();
        unsafe {
            let _session = MfSession::new()?;
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let attrs = {
                let mut a: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut a, 6).map_err(hr)?;
                a.ok_or_else(|| RecorderError::Other("no sink attributes".into()))?
            };
            attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(hr)?;
            // We are writing already-encoded samples; throttling would only add
            // latency to the Alt+C path.
            let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 0);
            let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);

            let writer =
                MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, &attrs).map_err(hr)?;

            // ---- video stream (pass-through) ----
            let subtype = if header.codec == 0 {
                MFVideoFormat_H264
            } else {
                MFVideoFormat_HEVC
            };
            let vtype = MFCreateMediaType().map_err(hr)?;
            vtype
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(hr)?;
            vtype.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(hr)?;
            vtype
                .SetUINT32(&MF_MT_AVG_BITRATE, header.bitrate)
                .map_err(hr)?;
            vtype
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(hr)?;
            set_attr_size(&vtype, &MF_MT_FRAME_SIZE, header.width, header.height)?;
            set_attr_ratio(&vtype, &MF_MT_FRAME_RATE, header.fps_num, header.fps_den)?;
            set_attr_ratio(&vtype, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
            if !header.sequence_header.is_empty() {
                let _ = vtype.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &header.sequence_header);
            }
            if header.codec == 0 {
                let _ = vtype.SetUINT32(&MF_MT_MPEG2_PROFILE, header.profile);
            }
            let vstream = writer.AddStream(&vtype).map_err(hr)?;
            // Identical in/out type ⇒ the sink writer inserts no transform.
            writer.SetInputMediaType(vstream, &vtype, None).map_err(hr)?;

            // ---- audio stream (AAC pass-through) ----
            let astream = if !audio.is_empty() {
                let atype = MFCreateMediaType().map_err(hr)?;
                atype
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(hr)?;
                atype.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(hr)?;
                atype
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)
                    .map_err(hr)?;
                atype.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).map_err(hr)?;
                atype
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(hr)?;
                atype
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)
                    .map_err(hr)?;
                atype
                    .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                    .map_err(hr)?;
                atype
                    .SetUINT32(
                        &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
                        0x29, // AAC-LC L2
                    )
                    .map_err(hr)?;
                let cfg = crate::media::audio::aac_decoder_config();
                atype.SetBlob(&MF_MT_USER_DATA, &cfg).map_err(hr)?;
                let s = writer.AddStream(&atype).map_err(hr)?;
                writer.SetInputMediaType(s, &atype, None).map_err(hr)?;
                Some(s)
            } else {
                None
            };

            writer.BeginWriting().map_err(hr)?;

            let base_pts = video.first().map(|p| p.pts_hns).unwrap_or(0);
            let video_end = video
                .last()
                .map(|p| p.pts_hns + p.duration_hns)
                .unwrap_or(base_pts);
            for pkt in video {
                let sample = make_sample(&pkt.data, pkt.pts_hns - base_pts, pkt.duration_hns, pkt.keyframe)?;
                writer.WriteSample(vstream, &sample).map_err(hr)?;
            }
            if let Some(s) = astream {
                for pkt in audio {
                    let end = pkt.pts_hns + pkt.duration_hns;
                    // `WriteSample` rejects negative stamps; clamping several
                    // pre-roll frames to 0 instead would stack them on one
                    // timestamp (players stutter/skip). Drop what is wholly
                    // outside the video, clamp at most the straddling frame.
                    if end <= base_pts || pkt.pts_hns >= video_end {
                        continue;
                    }
                    let t = (pkt.pts_hns - base_pts).max(0);
                    let sample = make_sample(&pkt.data, t, pkt.duration_hns, true)?;
                    writer.WriteSample(s, &sample).map_err(hr)?;
                }
            }

            let write = elapsed_ms(write_start);

            let finalize_start = Instant::now();
            writer.Finalize().map_err(hr)?;
            Ok(FlushTiming {
                snapshot: 0.0,
                write,
                finalize: elapsed_ms(finalize_start),
            })
        }
    }

    unsafe fn make_sample(
        data: &[u8],
        pts: i64,
        dur: i64,
        keyframe: bool,
    ) -> RResult<IMFSample> {
        let buffer = MFCreateMemoryBuffer(data.len() as u32).map_err(hr)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None).map_err(hr)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer.Unlock().map_err(hr)?;
        buffer.SetCurrentLength(data.len() as u32).map_err(hr)?;

        let sample = MFCreateSample().map_err(hr)?;
        sample.AddBuffer(&buffer).map_err(hr)?;
        sample.SetSampleTime(pts).map_err(hr)?;
        sample.SetSampleDuration(dur).map_err(hr)?;
        if keyframe {
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        }
        Ok(sample)
    }

    // -------------------------------------------------------------- misc
    pub(super) fn process_memory() -> ProcessMemory {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let read = unsafe {
            // The size tells Windows that this is the longer version.
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                std::ptr::from_mut(&mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        };
        if read.is_err() {
            return ProcessMemory::default();
        }
        ProcessMemory {
            working_set: counters.WorkingSetSize as u64,
            private: counters.PrivateUsage as u64,
        }
    }

    pub(super) fn boost_thread() {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
        // MMCSS "Capture" class prevents the scheduler from parking us while a
        // full-screen game hogs the CPU.
        unsafe {
            let mut task_index = 0u32;
            let class: Vec<u16> = "Capture\0".encode_utf16().collect();
            let h: HANDLE = AvSetMmThreadCharacteristicsW(
                PCWSTR(class.as_ptr()),
                &mut task_index,
            )
            .unwrap_or_default();
            let _ = h; // released implicitly at process exit
        }
    }

    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;

    /// How often the numbers go to the log, at `debug` level.
    const SUMMARY_EVERY: Duration = Duration::from_secs(60);

    // ------------------------------------------------------- capture loop
    pub(super) fn capture_loop(
        shared: Arc<SharedState>,
        cfg: RecorderConfig,
        fmt: Arc<Mutex<Option<VideoFormatHeader>>>,
    ) {
        let _session = match MfSession::new() {
            Ok(s) => s,
            Err(e) => {
                shared.fail(format!("Media Foundation unavailable: {e}"));
                return;
            }
        };

        let clock = QpcClock::from_shared(
            shared.qpc_origin.load(Ordering::Acquire),
            shared.qpc_freq.load(Ordering::Acquire),
        );
        let mut backoff_ms = 40u64;
        let mut last_summary = Instant::now();

        'outer: while !shared.stop_requested.load(Ordering::Acquire) {
            // ---------------- build (or rebuild) the graphics stack -------
            let mut gfx = match GraphicsStack::create(cfg.monitor_index) {
                Ok(g) => g,
                Err(e) => {
                    shared.set_state(EngineState::Recovering);
                    shared.fail(format!("{e}"));
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms * 2).min(2_000);
                    continue 'outer;
                }
            };

            let dst_w = if cfg.width == 0 { gfx.src_width } else { cfg.width } & !1;
            let dst_h = if cfg.height == 0 { gfx.src_height } else { cfg.height } & !1;

            // The surface format is only known once a real frame arrives: DXGI
            // can report `ModeDesc.Format = R16G16B16A16_FLOAT` and still hand
            // back BGRA8 surfaces (10-bit / HDR-capable desktops do exactly
            // that), so the converter is built from the first actual frame
            // instead of from the mode description.
            let mut converter: Option<ColorConverter> = None;

            let mut encoder = match HardwareEncoder::create(
                &gfx.device,
                dst_w,
                dst_h,
                cfg.target_fps,
                cfg.bitrate_kbps,
                cfg.codec,
                cfg.rate_control,
                cfg.gop_seconds,
                cfg.quality_level,
                &gfx.adapter_name,
                gfx.vram_mb,
            ) {
                Ok(e) => e,
                Err(e) => {
                    shared.fail(format!("encoder: {e}"));
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms * 2).min(2_000);
                    continue 'outer;
                }
            };

            *shared.encoder.write() = encoder.info.clone();
            *shared.dimensions.write() = encoder.dimensions();
            *fmt.lock() = Some(encoder.header.clone());
            *shared.last_error.write() = None;
            shared.set_state(EngineState::Buffering);

            let generation = shared.generation.load(Ordering::Acquire);
            let frame_interval = Duration::from_secs_f64(1.0 / cfg.target_fps.max(1) as f64);
            let frame_hns = HNS_PER_SECOND / cfg.target_fps.max(1) as i64;

            let mut next_deadline = Instant::now();
            let mut force_key = true;
            let ring = Arc::clone(&shared.ring);
            let mut store = |payload: Vec<u8>, pts_hns, duration_hns, keyframe| {
                ring.lock().push(EncodedPacket {
                    track: TrackKind::Video,
                    data: Arc::from(payload.into_boxed_slice()),
                    pts_hns,
                    duration_hns,
                    keyframe,
                    generation,
                });
            };

            // The latest picture is not in the recording yet.
            let mut unrecorded = false;

            // ---------------------------- steady-state capture ------------
            loop {
                if shared.stop_requested.load(Ordering::Acquire) {
                    break 'outer;
                }

                if shared.force_device_reset.swap(false, Ordering::AcqRel) {
                    log::warn!("[yascreenclipper] simulated device reset requested via IPC");
                    shared.device_resets.fetch_add(1, Ordering::Relaxed);
                    shared.generation.fetch_add(1, Ordering::AcqRel);
                    shared.set_state(EngineState::Recovering);
                    encoder.flush();
                    drop(encoder);
                    drop(converter);
                    if gfx.reacquire_duplication(cfg.monitor_index).is_err() {
                        std::thread::sleep(Duration::from_millis(backoff_ms));
                    }
                    continue 'outer;
                }

                // Frame pacing: sleep to the deadline, then spin the last 1 ms
                // for jitter under 0.3 ms without burning a whole core.
                let now = Instant::now();
                if now < next_deadline {
                    let remaining = next_deadline - now;
                    if remaining > Duration::from_millis(2) {
                        std::thread::sleep(remaining - Duration::from_millis(1));
                    }
                    while Instant::now() < next_deadline {
                        std::hint::spin_loop();
                    }
                }
                next_deadline += frame_interval;
                if Instant::now() > next_deadline + frame_interval * 4 {
                    // We fell badly behind (machine suspended, GPU stalled):
                    // resync rather than trying to catch up frame by frame.
                    next_deadline = Instant::now() + frame_interval;
                    shared.frames.lock().dropped();
                }

                shared.frames.lock().tick(Instant::now());
                if last_summary.elapsed() >= SUMMARY_EVERY {
                    last_summary = Instant::now();
                    if log::log_enabled!(log::Level::Debug) {
                        log::debug!(
                            "[yascreenclipper] {}, {} MB private",
                            shared.frame_stats(),
                            process_memory().private / (1024 * 1024)
                        );
                    }
                }

                if converter.as_ref().is_some_and(|c| !c.can_convert()) {
                    // The encoder has fallen behind. Windows keeps collecting
                    // changes until we ask for them, so what is on screen now is
                    // late, not lost.
                    shared.frames.lock().dropped();
                    if let Err(e) = encoder.drain(&mut store) {
                        log::warn!("[yascreenclipper] encoder drain failed: {e}");
                    }
                    continue;
                }

                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;

                let acquire = unsafe {
                    gfx.duplication
                        .AcquireNextFrame(0, &mut frame_info, &mut resource)
                };

                // Only valid until `ReleaseFrame`.
                let mut surface: Option<ID3D11Texture2D> = None;
                match acquire {
                    // `AccumulatedFrames == 0` means nothing was presented since
                    // the last acquire. The very first frame after arming looks
                    // like that and carries an empty surface in a different
                    // format, so it must never reach the converter.
                    Ok(()) if frame_info.AccumulatedFrames == 0 => {}
                    Ok(()) => match resource.as_ref().map(|r| r.cast::<ID3D11Texture2D>()) {
                        Some(Ok(t)) => surface = Some(t),
                        Some(Err(e)) => log::warn!("[yascreenclipper] frame cast failed: {e}"),
                        None => {}
                    },
                    // Nothing changed on screen.
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                    Err(e) if is_device_lost(&e) => {
                        log::warn!("[yascreenclipper] device lost during acquire: {e}");
                        let _ = unsafe { gfx.duplication.ReleaseFrame() };
                        shared.device_resets.fetch_add(1, Ordering::Relaxed);
                        shared.generation.fetch_add(1, Ordering::AcqRel);
                        shared.set_state(EngineState::Recovering);
                        encoder.flush();
                        drop(encoder);
                        drop(converter);
                        if gfx.reacquire_duplication(cfg.monitor_index).is_err() {
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                        }
                        continue 'outer;
                    }
                    Err(e) => {
                        log::warn!("[yascreenclipper] acquire error: {e}");
                        shared.frames.lock().dropped();
                        let _ = unsafe { gfx.duplication.ReleaseFrame() };
                        continue;
                    }
                }

                // Privacy mode: skip the encoder entirely. This only saves work;
                // the ring refuses packets on its own while gated, including the
                // one that was being encoded when the gate closed. When it lifts,
                // the next frame is forced to a key frame so the buffer restarts
                // cleanly, and has to be a new one: the last picture is from
                // before the pause.
                if shared.privacy_gate.load(Ordering::Acquire) {
                    force_key = true;
                    if let Some(converter) = converter.as_mut() {
                        converter.forget_latest();
                    }
                    shared.frames.lock().paused();
                } else {
                    if let Some(surface) = surface.as_ref() {
                        // Build the converter from the surface we actually got,
                        // and rebuild it (cheaply) if the desktop switches format
                        // underneath us.
                        if !converter.as_ref().is_some_and(|c| c.accepts(surface)) {
                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                            unsafe { surface.GetDesc(&mut desc) };
                            match ColorConverter::new(
                                &gfx.device,
                                &gfx.context,
                                desc.Width,
                                desc.Height,
                                desc.Format,
                                dst_w,
                                dst_h,
                                cfg.target_fps,
                            ) {
                                Ok(c) => converter = Some(c),
                                Err(e) => {
                                    shared.fail(format!("video processor: {e}"));
                                    let _ = unsafe { gfx.duplication.ReleaseFrame() };
                                    std::thread::sleep(Duration::from_millis(backoff_ms));
                                    backoff_ms = (backoff_ms * 2).min(2_000);
                                    continue 'outer;
                                }
                            }
                        }

                        let convert_start = Instant::now();
                        let conv = converter.as_mut().expect("converter built above");
                        if let Err(e) = conv.convert(surface) {
                            log::warn!("[yascreenclipper] color convert failed: {e}");
                            shared.frames.lock().dropped();

                            // Last-resort recovery: the surface changed while we
                            // were converting. Rebuild the whole stack instead of
                            // dropping frames forever.
                            let _ = unsafe { gfx.duplication.ReleaseFrame() };
                            shared.set_state(EngineState::Recovering);
                            encoder.flush();
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                            backoff_ms = (backoff_ms * 2).min(2_000);
                            continue 'outer;
                        }

                        // A successful conversion is the first proof that this
                        // stack actually works, so only now is it safe to reset
                        // the rebuild backoff.
                        backoff_ms = 40;
                        shared.frames.lock().converted(convert_start.elapsed());
                        unrecorded = true;
                    }

                    // If nothing changed, this is the same picture as last time,
                    // so that the timeline stays constant-frame-rate. Before the
                    // first change there is none.
                    if let Some(picture) = converter.as_ref().and_then(ColorConverter::latest) {
                        let pts = clock.now_hns();
                        let encode_start = Instant::now();
                        let accepted = encoder.submit(
                            picture,
                            pts,
                            frame_hns,
                            force_key,
                            frame_interval * 2,
                            &mut store,
                        );
                        match accepted {
                            Ok(true) => {
                                force_key = false;
                                shared
                                    .frames
                                    .lock()
                                    .recorded(encode_start, std::mem::take(&mut unrecorded));
                            }
                            Ok(false) => shared.frames.lock().dropped(),
                            Err(e) => {
                                log::warn!("[yascreenclipper] encoder submit failed: {e}");
                                shared.frames.lock().dropped();
                            }
                        }
                        if let Err(e) = encoder.drain(&mut store) {
                            log::warn!("[yascreenclipper] encoder drain failed: {e}");
                        }
                        shared.frames.lock().encoded(encode_start.elapsed());
                    }
                }

                // Always release, even on the timeout path - DXGI reference
                // counts the frame and will refuse the next acquire otherwise.
                unsafe {
                    let _ = gfx.duplication.ReleaseFrame();
                }
            }
        }

        shared.set_state(EngineState::Idle);
        shared.running.store(false, Ordering::Release);
    }

}

// ===========================================================================
//                        MACOS IMPLEMENTATION
// ===========================================================================

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::platform::macos;
    use std::ffi::{CStr, c_char, c_void};

    struct CallbackCtx {
        shared: Arc<SharedState>,
        fmt: Arc<Mutex<Option<VideoFormatHeader>>>,
        generation: u32,
        last_error: Mutex<Option<String>>,
    }

    extern "C" fn on_video(
        ctx: *mut c_void,
        data: *const u8,
        len: usize,
        pts_hns: i64,
        dur_hns: i64,
        keyframe: i32,
    ) {
        if ctx.is_null() || data.is_null() || len == 0 {
            return;
        }
        let c = unsafe { &*(ctx as *const CallbackCtx) };
        if c.shared.privacy_gate.load(Ordering::Acquire) {
            c.shared.frames.lock().paused();
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts(data, len) };
        c.shared.ring.lock().push(EncodedPacket {
            track: TrackKind::Video,
            data: Arc::from(slice),
            pts_hns,
            duration_hns: dur_hns,
            keyframe: keyframe != 0,
            generation: c.generation,
        });
        let now = Instant::now();
        let mut frames = c.shared.frames.lock();
        frames.tick(now);
        frames.recorded(now, true);
    }

    extern "C" fn on_audio(
        ctx: *mut c_void,
        data: *const u8,
        len: usize,
        pts_hns: i64,
        dur_hns: i64,
    ) {
        if ctx.is_null() || data.is_null() || len == 0 {
            return;
        }
        let c = unsafe { &*(ctx as *const CallbackCtx) };
        if c.shared.privacy_gate.load(Ordering::Acquire) {
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts(data, len) };
        c.shared.ring.lock().push(EncodedPacket {
            track: TrackKind::Audio,
            data: Arc::from(slice),
            pts_hns,
            duration_hns: dur_hns,
            keyframe: true,
            generation: c.generation,
        });
    }

    extern "C" fn on_header(
        ctx: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: u8,
        seq_hdr: *const u8,
        seq_len: usize,
    ) {
        if ctx.is_null() {
            return;
        }
        let c = unsafe { &*(ctx as *const CallbackCtx) };
        let sequence_header = if !seq_hdr.is_null() && seq_len > 0 {
            unsafe { std::slice::from_raw_parts(seq_hdr, seq_len).to_vec() }
        } else {
            Vec::new()
        };
        *c.shared.dimensions.write() = (width, height);
        *c.fmt.lock() = Some(VideoFormatHeader {
            width,
            height,
            fps_num: fps,
            fps_den: 1,
            bitrate: bitrate_bps,
            profile: 0,
            codec,
            sequence_header,
        });
        c.shared.set_state(EngineState::Buffering);
    }

    extern "C" fn on_status(ctx: *mut c_void, is_error: i32, msg: *const c_char) {
        if ctx.is_null() || msg.is_null() {
            return;
        }
        let c = unsafe { &*(ctx as *const CallbackCtx) };
        let text = unsafe { CStr::from_ptr(msg).to_string_lossy().into_owned() };
        if is_error != 0 {
            *c.last_error.lock() = Some(text);
        } else {
            log::info!("[yascreenclipper::macos] {text}");
        }
    }

    pub(super) fn capture_loop(
        shared: Arc<SharedState>,
        cfg: RecorderConfig,
        fmt: Arc<Mutex<Option<VideoFormatHeader>>>,
        game_gain: Arc<AtomicU32>,
        mic_gain: Arc<AtomicU32>,
    ) {
        let generation = shared.generation.load(Ordering::Acquire);
        let ctx = Box::new(CallbackCtx {
            shared: Arc::clone(&shared),
            fmt,
            generation,
            last_error: Mutex::new(None),
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mut adapter_buf = [0 as c_char; 256];
        let mut encoder_buf = [0 as c_char; 256];
        let mut is_hw = 0i32;
        let rc = match cfg.rate_control {
            RateControl::Cbr => 0u8,
            RateControl::Vbr => 1u8,
            RateControl::Quality => 2u8,
        };
        let codec = match cfg.codec {
            Codec::H264 => 0u8,
            Codec::Hevc => 1u8,
        };

        let handle = unsafe {
            macos::ysc_capture_start(
                cfg.monitor_index,
                cfg.width,
                cfg.height,
                cfg.target_fps,
                cfg.bitrate_kbps,
                codec,
                rc,
                cfg.gop_seconds,
                cfg.quality_level,
                i32::from(cfg.capture_system_audio),
                i32::from(cfg.capture_microphone),
                game_gain.as_ptr(),
                mic_gain.as_ptr(),
                ctx_ptr as *mut c_void,
                on_video,
                on_audio,
                on_header,
                on_status,
                adapter_buf.as_mut_ptr(),
                adapter_buf.len(),
                encoder_buf.as_mut_ptr(),
                encoder_buf.len(),
                &mut is_hw,
            )
        };

        if handle.is_null() {
            let reason = unsafe { &*ctx_ptr }
                .last_error
                .lock()
                .clone()
                .unwrap_or_else(|| "failed to start ScreenCaptureKit capture".into());
            shared.fail(reason);
            shared.running.store(false, Ordering::Release);
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            return;
        }

        let adapter_name = macos::cstr_buf(&adapter_buf);
        let friendly_name = macos::cstr_buf(&encoder_buf);
        *shared.encoder.write() = EncoderInfo {
            vendor: if is_hw != 0 {
                EncoderVendor::VideoToolbox
            } else {
                EncoderVendor::FfmpegSoftware
            },
            friendly_name,
            codec: cfg.codec.as_str().to_string(),
            hardware: is_hw != 0,
            adapter_name,
            dedicated_vram_mb: 0,
        };
        *shared.last_error.write() = None;
        shared.set_state(EngineState::Buffering);

        let mut was_gated = shared.privacy_gate.load(Ordering::Acquire);
        while !shared.stop_requested.load(Ordering::Acquire) {
            let gated = shared.privacy_gate.load(Ordering::Acquire);
            if was_gated && !gated {
                unsafe { macos::ysc_capture_force_keyframe(handle) };
            }
            was_gated = gated;
            if let Some(err) = unsafe { &*ctx_ptr }.last_error.lock().take() {
                shared.fail(err);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        unsafe {
            macos::ysc_capture_stop(handle);
            drop(Box::from_raw(ctx_ptr));
        }
        if !matches!(*shared.state.read(), EngineState::Error) {
            shared.set_state(EngineState::Idle);
        }
        shared.running.store(false, Ordering::Release);
    }

    pub(super) fn mux(
        path: &Path,
        header: &VideoFormatHeader,
        video: &[EncodedPacket],
        audio: &[EncodedPacket],
    ) -> RResult<FlushTiming> {
        let write_start = Instant::now();
        let cpath = macos::path_cstr(path).map_err(RecorderError::Other)?;
        let vpkts: Vec<macos::YscPacket> = video
            .iter()
            .map(|p| macos::YscPacket {
                data: p.data.as_ptr(),
                len: p.data.len(),
                pts_hns: p.pts_hns,
                dur_hns: p.duration_hns,
                keyframe: i32::from(p.keyframe),
            })
            .collect();
        let apkts: Vec<macos::YscPacket> = audio
            .iter()
            .map(|p| macos::YscPacket {
                data: p.data.as_ptr(),
                len: p.data.len(),
                pts_hns: p.pts_hns,
                dur_hns: p.duration_hns,
                keyframe: 1,
            })
            .collect();
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            macos::ysc_mux_mp4(
                cpath.as_ptr(),
                header.width,
                header.height,
                header.fps_num,
                header.codec,
                header.sequence_header.as_ptr(),
                header.sequence_header.len(),
                vpkts.as_ptr(),
                vpkts.len(),
                if apkts.is_empty() {
                    std::ptr::null()
                } else {
                    apkts.as_ptr()
                },
                apkts.len(),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc != 0 {
            return Err(RecorderError::Other(macos::cstr_buf(&err)));
        }
        Ok(FlushTiming {
            snapshot: 0.0,
            write: elapsed_ms(write_start),
            finalize: 0.0,
        })
    }

    pub(super) fn process_memory() -> ProcessMemory {
        let mut rss = 0u64;
        let mut private = 0u64;
        unsafe { macos::ysc_process_memory(&mut rss, &mut private) };
        ProcessMemory {
            working_set: rss,
            private,
        }
    }

    pub(super) fn enumerate_monitors() -> Vec<MonitorInfo> {
        let mut raw = [macos::YscMonitorInfo {
            index: 0,
            width: 0,
            height: 0,
            refresh_hz: 60,
            primary: 0,
            name: [0; 128],
        }; 16];
        let count = unsafe { macos::ysc_enumerate_monitors(raw.as_mut_ptr(), raw.len()) };
        raw[..count]
            .iter()
            .map(|m| MonitorInfo {
                index: m.index,
                name: macos::cstr_buf(&m.name),
                width: m.width,
                height: m.height,
                refresh_hz: m.refresh_hz,
                primary: m.primary != 0,
                adapter: "Apple Metal GPU".into(),
            })
            .collect()
    }
}

// ===========================================================================
//                        LINUX IMPLEMENTATION (FFmpeg + VA-API / NVENC)
// ===========================================================================

#[cfg(not(any(windows, target_os = "macos")))]
mod linux {
    use super::*;
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    #[derive(Clone, Copy)]
    enum LinuxEncoder {
        Vaapi,
        Nvenc,
        Software,
    }

    fn detect_encoder(codec: Codec) -> LinuxEncoder {
        let hw_vaapi = std::path::Path::new("/dev/dri/renderD128").exists();
        let encoders_out = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let (vaapi_name, nvenc_name) = match codec {
            Codec::H264 => ("h264_vaapi", "h264_nvenc"),
            Codec::Hevc => ("hevc_vaapi", "hevc_nvenc"),
        };
        if hw_vaapi && encoders_out.contains(vaapi_name) {
            LinuxEncoder::Vaapi
        } else if std::path::Path::new("/dev/nvidia0").exists()
            && encoders_out.contains(nvenc_name)
        {
            LinuxEncoder::Nvenc
        } else {
            LinuxEncoder::Software
        }
    }

    fn is_keyframe_nal(nal: &[u8], codec: Codec) -> bool {
        if nal.is_empty() {
            return false;
        }
        match codec {
            Codec::H264 => (nal[0] & 0x1F) == 5,
            Codec::Hevc => {
                let t = (nal[0] >> 1) & 0x3F;
                (16..=21).contains(&t)
            }
        }
    }

    pub(super) fn capture_loop(
        shared: Arc<SharedState>,
        cfg: RecorderConfig,
        fmt: Arc<Mutex<Option<VideoFormatHeader>>>,
        _game_gain: Arc<AtomicU32>,
        _mic_gain: Arc<AtomicU32>,
    ) {
        let enc = detect_encoder(cfg.codec);
        let monitors = enumerate_monitors();
        let mon = monitors
            .get(cfg.monitor_index as usize)
            .or_else(|| monitors.first());
        let dst_w = if cfg.width > 0 {
            cfg.width
        } else {
            mon.map_or(1920, |m| m.width)
        } & !1;
        let dst_h = if cfg.height > 0 {
            cfg.height
        } else {
            mon.map_or(1080, |m| m.height)
        } & !1;
        let fps = cfg.target_fps.max(1);
        let gop = fps.saturating_mul(cfg.gop_seconds.clamp(1, 10)).max(1);
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".into());

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "x11grab",
            "-framerate",
            &fps.to_string(),
            "-video_size",
            &format!("{dst_w}x{dst_h}"),
            "-i",
            &display,
        ]);

        let (vendor, friendly, hardware, format_name) = match (enc, cfg.codec) {
            (LinuxEncoder::Vaapi, Codec::H264) => {
                cmd.args([
                    "-vaapi_device",
                    "/dev/dri/renderD128",
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    "h264_vaapi",
                    "-b:v",
                    &format!("{}k", cfg.bitrate_kbps),
                    "-g",
                    &gop.to_string(),
                    "-bf",
                    "0",
                ]);
                (
                    EncoderVendor::Vaapi,
                    "FFmpeg VA-API (H.264)".to_string(),
                    true,
                    "h264",
                )
            }
            (LinuxEncoder::Vaapi, Codec::Hevc) => {
                cmd.args([
                    "-vaapi_device",
                    "/dev/dri/renderD128",
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    "hevc_vaapi",
                    "-b:v",
                    &format!("{}k", cfg.bitrate_kbps),
                    "-g",
                    &gop.to_string(),
                    "-bf",
                    "0",
                ]);
                (
                    EncoderVendor::Vaapi,
                    "FFmpeg VA-API (HEVC)".to_string(),
                    true,
                    "hevc",
                )
            }
            (LinuxEncoder::Nvenc, Codec::H264) => {
                cmd.args([
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p4",
                    "-tune",
                    "ull",
                    "-b:v",
                    &format!("{}k", cfg.bitrate_kbps),
                    "-g",
                    &gop.to_string(),
                    "-bf",
                    "0",
                ]);
                (
                    EncoderVendor::Nvenc,
                    "FFmpeg NVENC (H.264)".to_string(),
                    true,
                    "h264",
                )
            }
            (LinuxEncoder::Nvenc, Codec::Hevc) => {
                cmd.args([
                    "-c:v",
                    "hevc_nvenc",
                    "-preset",
                    "p4",
                    "-tune",
                    "ull",
                    "-b:v",
                    &format!("{}k", cfg.bitrate_kbps),
                    "-g",
                    &gop.to_string(),
                    "-bf",
                    "0",
                ]);
                (
                    EncoderVendor::Nvenc,
                    "FFmpeg NVENC (HEVC)".to_string(),
                    true,
                    "hevc",
                )
            }
            (LinuxEncoder::Software, Codec::H264) => {
                cmd.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-pix_fmt",
                    "yuv420p",
                    "-b:v",
                    &format!("{}k", cfg.bitrate_kbps),
                    "-g",
                    &gop.to_string(),
                ]);
                (
                    EncoderVendor::FfmpegSoftware,
                    "FFmpeg libx264 (software)".to_string(),
                    false,
                    "h264",
                )
            }
            (LinuxEncoder::Software, Codec::Hevc) => {
                cmd.args([
                    "-c:v",
                    "libx265",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-pix_fmt",
                    "yuv420p",
                    "-b:v",
                    &format!("{}k", cfg.bitrate_kbps),
                    "-g",
                    &gop.to_string(),
                ]);
                (
                    EncoderVendor::FfmpegSoftware,
                    "FFmpeg libx265 (software)".to_string(),
                    false,
                    "hevc",
                )
            }
        };

        cmd.args(["-f", format_name, "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                shared.fail(format!(
                    "could not start ffmpeg (install ffmpeg for Linux capture): {e}"
                ));
                shared.running.store(false, Ordering::Release);
                return;
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            shared.fail("ffmpeg stdout pipe missing");
            shared.running.store(false, Ordering::Release);
            return;
        };

        *shared.encoder.write() = EncoderInfo {
            vendor,
            friendly_name: friendly,
            codec: cfg.codec.as_str().to_string(),
            hardware,
            adapter_name: if hardware { "Linux GPU".into() } else { "CPU".into() },
            dedicated_vram_mb: 0,
        };
        *shared.dimensions.write() = (dst_w, dst_h);
        *fmt.lock() = Some(VideoFormatHeader {
            width: dst_w,
            height: dst_h,
            fps_num: fps,
            fps_den: 1,
            bitrate: cfg.bitrate_kbps * 1000,
            profile: 0,
            codec: if cfg.codec == Codec::H264 { 0 } else { 1 },
            sequence_header: Vec::new(),
        });
        shared.set_state(EngineState::Buffering);

        let generation = shared.generation.load(Ordering::Acquire);
        let frame_hns = HNS_PER_SECOND / fps as i64;
        let mut frame_idx: i64 = 0;
        let mut buf = [0u8; 64 * 1024];
        let mut pending = Vec::<u8>::with_capacity(256 * 1024);

        while !shared.stop_requested.load(Ordering::Acquire) {
            let n = match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            pending.extend_from_slice(&buf[..n]);

            // Split Annex-B stream on 4-byte start codes into access units.
            while let Some(pos) = pending[4..]
                .windows(4)
                .position(|w| w == [0, 0, 0, 1])
                .map(|p| p + 4)
            {
                let unit: Vec<u8> = pending.drain(..pos).collect();
                if unit.len() <= 4 {
                    continue;
                }
                if shared.privacy_gate.load(Ordering::Acquire) {
                    shared.frames.lock().paused();
                    continue;
                }
                let kf = is_keyframe_nal(&unit[4..], cfg.codec);
                let pts = frame_idx * frame_hns;
                frame_idx += 1;
                shared.ring.lock().push(EncodedPacket {
                    track: TrackKind::Video,
                    data: Arc::from(unit.into_boxed_slice()),
                    pts_hns: pts,
                    duration_hns: frame_hns,
                    keyframe: kf,
                    generation,
                });
                let now = Instant::now();
                let mut frames = shared.frames.lock();
                frames.tick(now);
                frames.recorded(now, true);
            }
        }

        let _ = child.kill();
        let _ = child.wait();
        shared.set_state(EngineState::Idle);
        shared.running.store(false, Ordering::Release);
    }

    pub(super) fn mux(
        path: &Path,
        header: &VideoFormatHeader,
        video: &[EncodedPacket],
        _audio: &[EncodedPacket],
    ) -> RResult<FlushTiming> {
        let write_start = Instant::now();
        let fmt_name = if header.codec == 0 { "h264" } else { "hevc" };
        let mut child = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                fmt_name,
                "-r",
                &header.fps_num.max(1).to_string(),
                "-i",
                "-",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
            ])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| RecorderError::Other(format!("ffmpeg mux spawn failed: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            for pkt in video {
                stdin.write_all(&pkt.data)?;
            }
        }
        let status = child
            .wait()
            .map_err(|e| RecorderError::Other(format!("ffmpeg mux wait failed: {e}")))?;
        if !status.success() {
            return Err(RecorderError::Other(format!(
                "ffmpeg mux exited with {status}"
            )));
        }
        Ok(FlushTiming {
            snapshot: 0.0,
            write: elapsed_ms(write_start),
            finalize: 0.0,
        })
    }

    pub(super) fn process_memory() -> ProcessMemory {
        let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
            return ProcessMemory::default();
        };
        let mut parts = statm.split_whitespace();
        let _size = parts.next();
        let rss_pages: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let bytes = rss_pages * 4096;
        ProcessMemory {
            working_set: bytes,
            private: bytes,
        }
    }

    pub(super) fn enumerate_monitors() -> Vec<MonitorInfo> {
        let out = Command::new("xrandr").arg("--query").output();
        let Ok(out) = out else {
            return vec![MonitorInfo {
                index: 0,
                name: "Display 1".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                primary: true,
                adapter: "Linux Display".into(),
            }];
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut monitors = Vec::new();
        for line in text.lines() {
            if !line.contains(" connected") {
                continue;
            }
            let name = line.split_whitespace().next().unwrap_or("Display").to_string();
            let primary = line.contains(" primary ");
            let mut w = 1920u32;
            let mut h = 1080u32;
            for tok in line.split_whitespace() {
                if let Some((res, _pos)) = tok.split_once('+') {
                    if let Some((ws, hs)) = res.split_once('x') {
                        if let (Ok(pw), Ok(ph)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                            w = pw;
                            h = ph;
                            break;
                        }
                    }
                }
            }
            monitors.push(MonitorInfo {
                index: monitors.len() as u32,
                name,
                width: w,
                height: h,
                refresh_hz: 60,
                primary,
                adapter: "Linux Display".into(),
            });
        }
        if monitors.is_empty() {
            monitors.push(MonitorInfo {
                index: 0,
                name: "Display 1".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                primary: true,
                adapter: "Linux Display".into(),
            });
        }
        monitors
    }
}

// ---------------------------------------------------------------------------
// Engine entry points
// ---------------------------------------------------------------------------

fn capture_thread_main(
    shared: Arc<SharedState>,
    cfg: RecorderConfig,
    fmt: Arc<Mutex<Option<VideoFormatHeader>>>,
    game_gain: Arc<AtomicU32>,
    mic_gain: Arc<AtomicU32>,
) {
    #[cfg(windows)]
    {
        let _ = (game_gain, mic_gain);
        win::capture_loop(shared, cfg, fmt);
    }
    #[cfg(target_os = "macos")]
    mac::capture_loop(shared, cfg, fmt, game_gain, mic_gain);
    #[cfg(not(any(windows, target_os = "macos")))]
    linux::capture_loop(shared, cfg, fmt, game_gain, mic_gain);
}

fn mux_packets_to_mp4(
    path: &Path,
    header: &VideoFormatHeader,
    video: &[EncodedPacket],
    audio: &[EncodedPacket],
) -> RResult<FlushTiming> {
    #[cfg(windows)]
    return win::mux(path, header, video, audio);
    #[cfg(target_os = "macos")]
    return mac::mux(path, header, video, audio);
    #[cfg(not(any(windows, target_os = "macos")))]
    return linux::mux(path, header, video, audio);
}

/// In bytes, zero if the OS won't say.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessMemory {
    /// What is in physical memory right now.
    pub working_set: u64,
    /// What only this process uses, paged out or not.
    pub private: u64,
}

pub fn process_memory() -> ProcessMemory {
    #[cfg(windows)]
    return win::process_memory();
    #[cfg(target_os = "macos")]
    return mac::process_memory();
    #[cfg(not(any(windows, target_os = "macos")))]
    return linux::process_memory();
}

fn set_thread_priority_above_normal() {
    #[cfg(windows)]
    win::boost_thread();
}

// ---------------------------------------------------------------------------
// Monitor enumeration (used by the settings panel)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub primary: bool,
    pub adapter: String,
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dxgi::*;
        let mut out = Vec::new();
        unsafe {
            let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
                return out;
            };
            let mut flat = 0u32;
            let mut ai = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                let Ok(adesc) = adapter.GetDesc1() else {
                    ai += 1;
                    continue;
                };
                let adapter_name = String::from_utf16_lossy(
                    &adesc.Description[..adesc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(adesc.Description.len())],
                );
                let mut oi = 0u32;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    if let Ok(odesc) = output.GetDesc() {
                        let r = odesc.DesktopCoordinates;
                        out.push(MonitorInfo {
                            index: flat,
                            name: String::from_utf16_lossy(
                                &odesc.DeviceName[..odesc
                                    .DeviceName
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(odesc.DeviceName.len())],
                            ),
                            width: (r.right - r.left) as u32,
                            height: (r.bottom - r.top) as u32,
                            refresh_hz: 0,
                            primary: r.left == 0 && r.top == 0,
                            adapter: adapter_name.clone(),
                        });
                    }
                    flat += 1;
                    oi += 1;
                }
                ai += 1;
            }
        }
        out
    }
    #[cfg(target_os = "macos")]
    return mac::enumerate_monitors();
    #[cfg(not(any(windows, target_os = "macos")))]
    return linux::enumerate_monitors();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(buffer_seconds: u32) -> RecorderConfig {
        RecorderConfig {
            buffer_seconds,
            ..RecorderConfig::default()
        }
    }

    /// An engine that looks armed and holds one frame, without touching the
    /// GPU: the save path only needs the ring.
    fn armed_engine(cfg: RecorderConfig) -> CaptureEngine {
        let engine = CaptureEngine::new();
        engine.install_config(|| cfg);
        engine.shared.running.store(true, Ordering::Release);
        engine.shared.set_state(EngineState::Buffering);
        engine.shared.ring.lock().push(EncodedPacket {
            track: TrackKind::Video,
            data: Arc::from(vec![0u8; 16].into_boxed_slice()),
            pts_hns: 0,
            duration_hns: HNS_PER_SECOND / 60,
            keyframe: true,
            generation: 1,
        });
        engine
    }

    /// Undoes `armed_engine`, so dropping the engine has nothing to stop.
    fn disarm(engine: &CaptureEngine) {
        engine.shared.running.store(false, Ordering::Release);
    }

    #[test]
    fn a_failed_save_leaves_the_engine_state_alone() {
        // A file where the output folder should be: the save gets past the
        // snapshot and then fails.
        let blocker = std::env::temp_dir().join(format!(
            "yascreenclipper-flush-test-{}",
            std::process::id()
        ));
        std::fs::write(&blocker, b"x").unwrap();
        let engine = armed_engine(RecorderConfig {
            output_dir: blocker.join("clips"),
            ..config(60)
        });
        *engine.video_format.lock() = Some(VideoFormatHeader::default());

        assert!(engine.flush_to_disk(None).is_err());
        let stats = engine.stats();
        assert_eq!(stats.state, EngineState::Buffering);
        assert!(!stats.flushing, "a failed save must not stay on SAVING");

        disarm(&engine);
        std::fs::remove_file(&blocker).ok();
    }

    #[test]
    fn a_save_that_fails_early_clears_the_flag_too() {
        let engine = armed_engine(config(60));
        // No header yet: the encoder has not produced anything.
        assert!(engine.flush_to_disk(None).is_err());
        assert!(!engine.stats().flushing);

        engine.shared.ring.lock().clear();
        assert!(matches!(
            engine.flush_to_disk(None),
            Err(RecorderError::EmptyBuffer)
        ));
        assert!(!engine.stats().flushing);
        disarm(&engine);
    }

    #[test]
    fn live_settings_reach_the_engine_and_encoder_settings_wait() {
        let engine = CaptureEngine::new();
        engine.install_config(|| config(60));
        engine.apply_live(|| RecorderConfig {
            game_volume: 40,
            bitrate_kbps: 30_000,
            output_dir: PathBuf::from("elsewhere"),
            ..config(120)
        });
        let now = engine.config();
        assert_eq!(now.buffer_seconds, 120);
        assert_eq!(now.output_dir, PathBuf::from("elsewhere"));
        assert_eq!(engine.game_gain.load(Ordering::Acquire), 400);
        assert_eq!(now.bitrate_kbps, 12_000, "needs an encoder restart");
    }

    #[test]
    fn the_privacy_gate_set_before_a_start_holds_through_it() {
        let engine = CaptureEngine::new();
        engine.set_privacy_gate(true);
        engine.install_config(|| config(60));
        assert!(engine.stats().privacy_active);
        engine.shared.ring.lock().push(EncodedPacket {
            track: TrackKind::Audio,
            data: Arc::from(vec![0u8; 16].into_boxed_slice()),
            pts_hns: 0,
            duration_hns: 1,
            keyframe: true,
            generation: 1,
        });
        assert_eq!(engine.stats().ring_bytes, 0);
    }

    /// The capture loop overwrites a texture once this count is back to zero.
    #[cfg(windows)]
    #[test]
    fn a_sample_counts_as_in_use_until_everyone_has_released_it() {
        use windows::core::w;
        use windows::Win32::System::LibraryLoader::LoadLibraryW;
        if unsafe { LoadLibraryW(w!("mfplat.dll")) }.is_err() {
            eprintln!("skipped: this Windows has no Media Foundation");
            return;
        }
        let _session = win::MfSession::new().unwrap();
        let in_use = Arc::new(AtomicU32::new(0));
        let ours = win::tracked_sample(&in_use).unwrap();
        let encoders = ours.clone();
        let repeated = win::tracked_sample(&in_use).unwrap();
        assert_eq!(in_use.load(Ordering::Acquire), 2);

        drop(ours);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(in_use.load(Ordering::Acquire), 2, "the encoder still holds it");

        drop(encoders);
        drop(repeated);
        // Media Foundation may call back from another thread.
        let deadline = Instant::now() + Duration::from_secs(5);
        while in_use.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "never released");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_restart_after_a_disarm_does_not_rearm() {
        let engine = CaptureEngine::new();
        let stats = engine
            .restart(|| panic!("a disarmed engine must not read a config"))
            .unwrap();
        assert_eq!(stats.state, EngineState::Idle);
        assert!(!engine.is_running());
    }

    #[test]
    fn nothing_starts_once_the_app_is_quitting() {
        let engine = CaptureEngine::new();
        engine.shutdown(Instant::now() + Duration::from_secs(1));
        assert!(matches!(
            engine.start(|| config(60)),
            Err(RecorderError::ShuttingDown)
        ));
    }

    #[test]
    fn shutdown_gives_up_on_a_busy_engine() {
        let engine = CaptureEngine::new();
        // Another thread is in the middle of a start or stop that never ends.
        let _busy = engine.lifecycle.lock();
        let t0 = Instant::now();
        engine.shutdown(t0 + Duration::from_millis(50));
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_stuck_thread_is_abandoned_at_the_deadline() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let stuck = std::thread::spawn(move || {
            let _ = wait.recv();
        });
        assert!(!join_by(stuck, Some(Instant::now() + Duration::from_millis(30))));
        drop(release);
        assert!(join_by(std::thread::spawn(|| {}), None));
    }

    #[test]
    fn only_a_change_to_an_encoder_field_needs_a_restart() {
        let base = RecorderConfig::default();
        assert!(!base.needs_restart(&base.clone()));

        let changed = |change: fn(&mut RecorderConfig)| {
            let mut next = base.clone();
            change(&mut next);
            base.needs_restart(&next)
        };

        let encoder: [fn(&mut RecorderConfig); 11] = [
            |c| c.target_fps = 120,
            |c| c.width = 1280,
            |c| c.height = 720,
            |c| c.bitrate_kbps = 8_000,
            |c| c.codec = Codec::Hevc,
            |c| c.rate_control = RateControl::Vbr,
            |c| c.gop_seconds = 2,
            |c| c.quality_level = 90,
            |c| c.monitor_index = 1,
            |c| c.capture_system_audio = false,
            |c| c.capture_microphone = true,
        ];
        for (i, change) in encoder.into_iter().enumerate() {
            assert!(changed(change), "encoder field {i} must restart");
        }

        let live: [fn(&mut RecorderConfig); 5] = [
            |c| c.buffer_seconds = 30,
            |c| c.game_volume = 50,
            |c| c.mic_volume = 50,
            |c| c.output_dir = PathBuf::from("elsewhere"),
            |c| c.output_subfolder = Some("cs2".into()),
        ];
        for (i, change) in live.into_iter().enumerate() {
            assert!(!changed(change), "live field {i} must not restart");
        }
    }
}

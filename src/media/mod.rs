//! Media subsystem: capture, encode, buffer, mux, trim.

pub mod audio;
pub mod encoder_events;
pub mod gif;
pub mod library;
pub mod recorder;
pub mod ring;
pub mod telemetry;

pub use library::TrimResult;
pub use recorder::{
    CaptureEngine, ClipWriteResult, Codec, EncoderInfo, EncoderVendor, EngineState, EngineStats,
    MonitorInfo, RecorderConfig, RecorderError,
};

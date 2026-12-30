//! Host-OS integration that has no business being in the UI or the engine.
//!
//! Windows is the only target, so these modules call Win32 directly: there are
//! no platform stubs and no cfg gates.

pub mod autostart;
pub mod dialog;
pub mod gamepad;
pub mod hotkeys;
pub mod instance;
pub mod notify;
pub mod sound;
pub mod tray;
pub mod update;
pub mod win32;

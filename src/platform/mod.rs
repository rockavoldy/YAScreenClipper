//! Host-OS integration for Windows, macOS and Linux.

pub mod autostart;
pub mod dialog;
pub mod gamepad;
pub mod hotkeys;
pub mod instance;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod notify;
pub mod sound;
pub mod tray;
pub mod update;
pub mod win32;

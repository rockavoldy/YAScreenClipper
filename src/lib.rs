//! YAScreenClipper — instant replay and game clipping for Windows.
//!
//! # Architecture
//!
//! ```text
//! main.rs ──> app::run()          bootstrap: tray, hotkeys, window, loops
//!
//!   ui::deck ───────┐             what it looks like: shows a Snapshot
//!   runtime::tray ──┤ Intent      tray, hotkey and second-launch drains
//!   runtime::* ─────┤ news        stats, foreground, ECO and gamepad loops
//!                   v
//!   controller ───────────────>   what the app does: one operation at a time
//!                   │ Effect
//!                   v
//!   runtime::driver ──────────>   background jobs, window calls, toasts
//!
//!   state::AppState               engine + settings + clip metadata
//!   policy::*                     pure rules: games, privacy, ECO
//!   platform::*                   win32 / tray / hotkeys / toast / autostart
//! ```
//!
//! `controller`, `state`, `policy` and `platform` never refer to `ui`.
//!
//! # Threading
//!
//! The engine is synchronous and blocking by design. It is never called from
//! the render path: `runtime` spawns everything through `cx.background_spawn`
//! and hands the results to the controller. The two hot spots are the 4 Hz stats
//! poll and the 2 s foreground poll.

// gpui's element builders nest deeply enough that a plain `#[test]` in a view
// module overflows the default macro recursion budget.
#![recursion_limit = "512"]
//
// Two gotchas worth knowing before adding tests to a UI module:
//
// 1. **Never `use gpui_kit::*;` in a module that contains `#[test]`.** gpui
//    re-exports an attribute macro named `test`, so the glob shadows the
//    built-in attribute and rustc dies inside the macro with SIGBUS. Import
//    what you need by name instead.
// 2. Tests that need a `Context` live in `ui/deck_tests.rs`, not inline in
//    `deck.rs`: a `#[test]` inside that render module also overflows the macro
//    recursion budget.

pub mod app;
pub mod atomic_file;
pub mod clipmeta;
pub mod controller;
pub mod foreground;
pub mod format;
pub mod logging;
pub mod media;
pub mod platform;
pub mod policy;
pub mod power;
pub mod runtime;
pub mod settings;
pub mod state;
pub mod ui;

/// Entry point used by `main.rs`. Kept as a function (rather than inlined into
/// `main`) so the `windows_subsystem` attribute stays the only thing in the
/// binary.
pub fn run() {
    app::run();
}

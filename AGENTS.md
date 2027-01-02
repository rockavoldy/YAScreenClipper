# AGENTS.md

YAScreenClipper is a cross-platform native desktop app (Windows, macOS, Linux): one Rust crate at the repo root, UI in **GPUI** (`gpui-kit`). The Tauri/React/WebView2 shell is gone — there is no Node, npm, frontend build, or `src-tauri/` directory.

## Commands

Run from the repo root:

```powershell
# All platforms (CI steps)
cargo check --all-targets
cargo test
cargo clippy --all-targets -- -D warnings
cargo check --release              # compiles gpui HLSL shaders on Windows
cargo run                          # debug build keeps a console for log output
cargo build --release
```

From macOS/Linux you can cross-check the Windows code paths without linking:

```bash
cargo check --target x86_64-pc-windows-msvc
```

Single test: `cargo test some_test_name`.

Prerequisites:
- Rust **1.98+** (the GPUI stack uses `Option::map_or_default`).
- **Windows**: Visual Studio C++ build tools + Windows SDK (`fxc.exe` for HLSL; gpui finds it via the SDK registry, or set `GPUI_FXC_PATH`).
- **macOS**: Xcode / Command Line Tools (`clang` compiles `native/macos_bridge.m` against Apple system frameworks; no extra Cargo crates).
- **Linux**: `pkg-config`, GTK 3, libxkbcommon, libxcb, Wayland, fontconfig, libayatana-appindicator3 (for `gpui` / `tray-icon` / `global-hotkey`); runtime capture uses `ffmpeg` (VA-API / NVENC / libx264/libx265) and X11 tools (`xrandr`, `xdotool`).

Windows packaging (version pinned deliberately — the config schema rejects unknown fields):

```powershell
cargo install cargo-packager --version 0.11.8 --locked
cargo packager --release
```

## Architecture

- `src/main.rs` → `yascreenclipper_lib::run()` → `app::run()` in `src/app.rs`. Bootstrap order matters: logging, the single-instance claim (`platform/instance.rs`), `AppState`, autostart reconciliation, gpui init/theme, tray + global hotkeys **on the main thread**, window, runtime loops, launch tasks.
- `src/controller.rs` (`Controller`) decides what the app does, without any GPUI types. Buttons, tray, hotkeys and loops send it an `Intent` or news; it returns `Effect`s, which `src/runtime/driver.rs` carries out. Every arm, disarm, restart and save must go through it, because it runs one operation at a time.
- `src/ui/deck.rs` is the single root view; `capture_card`, `settings`, `hotkey_input`, `theme` are its components. It shows the controller's `Snapshot` and holds only view state. There is one window. Nothing outside `src/ui` and `src/app.rs` may import `crate::ui`.
- `src/state.rs` (`AppState`) replaces the old Tauri commands. Its methods are synchronous and potentially blocking. **Never call them from the render path**: return a `Job` from the controller, or use `cx.background_spawn(...)` as `src/runtime/*` does.
- `src/runtime/*` holds the driver and the background loops (4 Hz stats, 2 s foreground poll, ECO, tray/hotkey events). `src/policy/*` is pure, unit-tested UI/session logic (ported from the old Vitest suites).
- Platform backends are split cleanly with `#[cfg(...)]`:
  - **Windows** (`media/recorder.rs` `mod win`, `media/audio.rs`, `media/library.rs`, `media/gif.rs`): DXGI Desktop Duplication → `ID3D11VideoProcessor` (auto-processing, edge enhancement & noise reduction explicitly disabled) → Media Foundation hardware MFT (NVENC / AMD AMF / Intel QSV) + WASAPI loopback/mic + `IMFSinkWriter`.
  - **macOS** (`native/macos_bridge.m`, `platform/macos.rs`, `media/recorder.rs` `mod mac`): ScreenCaptureKit (`SCStream`, NV12 BT.709, no sharpening) → VideoToolbox hardware H.264/HEVC → `AudioConverter` AAC-LC (system audio) → `AVAssetWriter` pass-through MP4 muxer; GPUI renders via Metal.
  - **Linux** (`media/recorder.rs` `mod linux`): `ffmpeg` pipeline auto-probing VA-API (AMD/Intel `/dev/dri/renderD128`) → NVENC → `libx264`/`libx265`, X11 capture (`x11grab`), stream-copy mux/trim via `ffmpeg`/`ffprobe`.
  - `platform/win32.rs` stays named `win32` to avoid churn in callers; it dispatches window controls, `shell_open`, and file clipboard copy across Windows, macOS (AppKit), and Linux (`xdg-open`, `wl-copy`/`xclip`).

## Gotchas

- **Never `use gpui_kit::*;` in a module containing `#[test]`** — gpui re-exports a `test` attribute macro that shadows the built-in and crashes rustc. Import names explicitly.
- Test behaviour in `controller.rs`, which needs no window: craft an `Outcome` instead of running a `Job`. Tests needing a GPUI `Context` live in `src/ui/deck_tests.rs`, not inline in `deck.rs`; a `#[test]` there overflows the macro recursion budget (`#![recursion_limit = "512"]` exists for this).
- `AppState::new()` uses the real user config directory (`%APPDATA%\YAScreenClipper` on Windows, `~/Library/Application Support/YAScreenClipper` on macOS, `$XDG_CONFIG_HOME/yascreenclipper` on Linux). Tests must use `AppState::open` with paths in a temp folder (see `temp_state` in `state.rs`) and never touch user config.
- `policy::eco::effective_config` is the only place that turns settings and ECO into a `RecorderConfig`. Pass it to `CaptureEngine` as a closure, so the engine reads the settings when the request's turn comes. Change settings only through `AppState::edit_settings`.
- Global hotkeys are OS-exclusive per process. Tests drive a recorder trait instead of registering real hotkeys; keep it that way.
- Gamepad hotkeys (`gilrs`) are currently Windows-only (`Listener` is a no-op elsewhere).
- Settings JSON is camelCase and byte-compatible with the old Tauri build — keep field names, defaults, and clamps. Clips default to `%USERPROFILE%\Videos\YAScreenClipper` (Windows), `~/Movies/YAScreenClipper` (macOS), or `$XDG_VIDEOS_DIR/YAScreenClipper` / `~/Videos/YAScreenClipper` (Linux).
- Many features are **deferred but still persisted/inert**: REC HUD, video playback, trimmer/split/PNG/GIF UI, per-game profile editor, STATS tab, onboarding, signed auto-update. The settings fields and engine code exist; do not assume the UI is wired. `CHANGELOG.md` is the authoritative list.
- Known platform gaps: macOS microphone capture is not wired yet (system audio via ScreenCaptureKit is); Linux Wayland capture and audio loopback/mic capture are not wired yet.
- Keep the release profile (`opt-level = "s"`, `lto`, `panic = "abort"`, `strip`) — it produces the intended small single binary.
- Release: run `release.yml` from the Actions tab and pick major, minor or patch. It bumps the version in a `prepare` job, runs tests and platform builds (Windows installers, macOS tarball, Linux tarball) in parallel, and commits, tags and publishes only if all succeed. Don't bump the version or push tags by hand. Installer names and `latest.json` derive from the manifest version.
- `build.rs` embeds the icon via `rc.exe` on Windows (must **not** add a second manifest — causes `CVT1100: duplicate resource`; gpui already embeds one), delay-loads Media Foundation on Windows, and compiles `native/macos_bridge.m` via `clang` on macOS.
- Windows FFI splits crate versions: the engine pins `windows 0.58`, UI/tray pull `windows-sys 0.61`. `platform/win32.rs` passes native handles as `isize`; don't hand typed HWNDs across that boundary.
- On Windows, the encoder goes on reading a texture after `ProcessInput` returns. Write only to a `Picture` that `is_free()`, and make its samples with `Picture::sample`, which tracks when they are released. `media/encoder_events.rs` (what an async encoder has asked for) and `media/telemetry.rs` (frame counts and percentiles) are pure; test there.
- On Windows, explicitly keep `VideoProcessorSetStreamAutoProcessingMode(..., false)` and disable `EDGE_ENHANCEMENT` / `NOISE_REDUCTION` filters so GPU drivers do not inject artificial sharpening.
- Logging uses `RUST_LOG` via `env_logger`, defaulting to `yascreenclipper=info,warn`. Windows release builds are `windows_subsystem = "windows"` (no console), so `src/logging.rs` writes to `yascreenclipper.log` next to `settings.json`, panics included.
- Autostart passes `--hidden` (`platform/autostart.rs`: Run key on Windows, LaunchAgent plist on macOS, XDG `.desktop` on Linux). A window opened that way must be shown the first time through GPUI, see `MainWindow::never_shown` in `runtime/driver.rs`.

## References

- `README.md` — build/packaging and platform prerequisites.
- `CHANGELOG.md` — Tauri→GPUI migration, remaining deferred features.
- `.github/workflows/ci.yml`, `release.yml` — exact gates and release/version rules. Steps they share are in `.github/actions/`, which also pins the `cargo-packager` version.

# AGENTS.md

YAScreenClipper is a Windows-only native desktop app: one Rust crate at the repo root, UI in **GPUI** (`gpui-kit`). The Tauri/React/WebView2 shell is gone — there is no Node, npm, frontend build, or `src-tauri/` directory. `media/*` is the old capture engine (DXGI Desktop Duplication, Media Foundation, WASAPI, ring buffer) kept intact.

## Commands

Run from the repo root. Windows is the shipping target:

```powershell
cargo check --all-targets          # CI step 1
cargo test                         # CI step 2
cargo clippy --all-targets -- -D warnings   # CI step 3: warnings fail
cargo check --release              # CI step 4: compiles gpui HLSL shaders
cargo run                          # debug build keeps a console for log output
cargo build --release              # -> target/release/yascreenclipper.exe
```

The crate only builds for Windows; CI runs there. From another OS, `cargo check --target x86_64-pc-windows-msvc` type-checks it (see `README.md`), but tests need Windows.

Single test: `cargo test some_test_name`.

Prerequisites: Rust **1.98+** (the GPUI stack uses `Option::map_or_default`), Visual Studio C++ build tools + Windows SDK. Release builds need `fxc.exe` (HLSL); gpui finds it via the SDK registry, or set `GPUI_FXC_PATH`.

Packaging (version pinned deliberately — the config schema rejects unknown fields):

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
- Windows is the only target: platform code calls Win32 directly, with no non-Windows stubs. Don't add them.

## Gotchas

- **Never `use gpui_kit::*;` in a module containing `#[test]`** — gpui re-exports a `test` attribute macro that shadows the built-in and crashes rustc. Import names explicitly.
- Test behaviour in `controller.rs`, which needs no window: craft an `Outcome` instead of running a `Job`. Tests needing a GPUI `Context` live in `src/ui/deck_tests.rs`, not inline in `deck.rs`; a `#[test]` there overflows the macro recursion budget (`#![recursion_limit = "512"]` exists for this).
- `AppState::new()` uses the real `%APPDATA%\YAScreenClipper` files. Tests must use `AppState::open` with paths in a temp folder (see `temp_state` in `state.rs`) and never touch user config.
- `policy::eco::effective_config` is the only place that turns settings and ECO into a `RecorderConfig`. Pass it to `CaptureEngine` as a closure, so the engine reads the settings when the request's turn comes. Change settings only through `AppState::edit_settings`.
- Global hotkeys are OS-exclusive per process. Tests drive a recorder trait instead of registering real hotkeys; keep it that way.
- Settings JSON is camelCase and byte-compatible with the old Tauri build — keep field names, defaults, and clamps. Data files: `%APPDATA%\YAScreenClipper\{settings.json,clip_meta.json,yascreenclipper.log}` (the app only reads `clip_meta.json`, for the favourites that clean-up must skip); clips default to `%USERPROFILE%\Videos\YAScreenClipper`.
- Many features are **deferred but still persisted/inert**: REC HUD, video playback, trimmer/split/PNG/GIF UI, per-game profile editor, STATS tab, onboarding, signed auto-update. The settings fields and engine code exist; do not assume the UI is wired. `CHANGELOG.md` is the authoritative list.
- Keep the release profile (`opt-level = "s"`, `lto`, `panic = "abort"`, `strip`) — it produces the intended single ~6 MB exe.
- Release: run `release.yml` from the Actions tab and pick major, minor or patch. It runs the tests and builds the bumped version in parallel jobs, and commits, tags and publishes only if both succeed. Don't bump the version or push tags by hand. Installer names and `latest.json` derive from the manifest version.
- `build.rs` embeds the icon via `rc.exe` (missing compiler is only a warning), delay-loads Media Foundation, and must **not** add a second manifest (causes `CVT1100: duplicate resource`; gpui already embeds one).
- Windows FFI splits crate versions: the engine pins `windows 0.58`, UI/tray pull `windows-sys 0.61`. `platform/win32.rs` passes HWNDs as `isize`; don't hand typed HWNDs across that boundary.
- The encoder goes on reading a texture after `ProcessInput` returns. Write only to a `Picture` that `is_free()`, and make its samples with `Picture::sample`, which tracks when they are released. `media/encoder_events.rs` (what an async encoder has asked for) and `media/telemetry.rs` (frame counts and percentiles) are pure; test there.
- Logging uses `RUST_LOG` via `env_logger`, defaulting to `yascreenclipper=info,warn`. Release builds are `windows_subsystem = "windows"` (no console), so `src/logging.rs` writes to `%APPDATA%\YAScreenClipper\yascreenclipper.log` there, panics included.
- The Run key starts the app with `--hidden` (`platform/autostart.rs`). A window opened that way must be shown the first time through GPUI, see `MainWindow::never_shown` in `runtime/driver.rs`.

## References

- `README.md` — build/packaging and the cross-check from a non-Windows host.
- `CHANGELOG.md` — Tauri→GPUI migration, remaining deferred features.
- `.github/workflows/ci.yml`, `release.yml` — exact gates and release/version rules. Steps they share are in `.github/actions/`, which also pins the `cargo-packager` version.

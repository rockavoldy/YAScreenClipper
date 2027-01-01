# Changelog

All notable changes to **YAScreenClipper** are documented here. The project follows [Keep a Changelog](https://keepachangelog.com/) and [Semantic Versioning](https://semver.org/).

## [Unreleased] — Tauri → GPUI migration

YAScreenClipper's UI moved from a Tauri v2 shell + React/WebView2 frontend to a **native
GPUI** desktop app. The capture engine is unchanged; the shell, the UI and the
IPC layer are gone.

### Added

- **Hotkeys can bind a controller button.** Clicking a hotkey badge and pressing
  a gamepad button records it as `Pad+<n>` in the same `hotkeySave` /
  `hotkeyToggle` field as a keyboard chord; the badge shows `Button 0`,
  `Button 1`, etc. `gilrs` drives the backend so controllers Windows does not
  expose through XInput work too. Controllers are only polled while a button is
  bound or being recorded.
- **A log file.** Release builds used to discard their log. It is now in
  `%APPDATA%\YAScreenClipper\yascreenclipper.log`, crashes included. At 1 MB it
  becomes `yascreenclipper.old.log`, so the two never take more than 2 MB. Nothing
  is sent anywhere.

### Changed

- **Only games count as games.** Anything except Explorer and YAScreenClipper used
  to count, so privacy mode recorded browsers and chat apps, auto-save fired after
  leaving any app, and every app got its own clip folder. Now an app counts as a
  game when its window fills the monitor and it isn't a common non-game such as a
  browser. Settings → Games lists recent apps, says what each one counts as, and
  lets you override it (new `gameOverrides` field). A game that runs in a window
  needs that once. If Windows can't identify the focused app, privacy mode keeps
  recording, so `Alt+C` still works.
- **Auto-save on game exit survives a brief gap.** Windows often reports no focused
  window while a fullscreen game closes, and the save was skipped then.
- **Native UI (gpui-kit 1.2 / gpui 0.3).** One window, one Rust view tree.
  No WebView2 runtime, no Node build step, no IPC bridge. The release artifact
  is a single `yascreenclipper.exe` plus the usual NSIS/MSI installers.
- **Neutral, barebones UI.** The neon cyan/magenta/lime palette and the brand
  logotype are gone. The deck is light-only: white content, `#F3F3F3`
  titlebar/footer, one-pixel `#DEDEDE` borders, near-black filled buttons and
  Segoe UI / Consolas. Hue is reserved for status (armed green, warning amber,
  error red).
- **Native Win32 window chrome.** The frameless custom titlebar is gone, along
  with its Hide and Quit buttons. Windows draws close, minimize and maximize,
  and the window title is `YAScreenClipper`.
- **`settings.json` is byte-compatible.** Same path (`%APPDATA%\YAScreenClipper`), same
  field names and clamps; an existing install keeps its settings, hotkeys,
  favourites and tags. Fields belonging to deferred features are still persisted
  and simply unused.
- **Save feedback is inverted on purpose.** Previously a toast appeared only when
  the trimmer was *not* going to open. Now every hotkey/tray save raises a native
  toast, and the deck is raised *in addition* only when the foreground is
  positively YAScreenClipper or the desktop. This is the documented behaviour change
  from the migration Q&A, not a regression.
- **Build requirements:** Rust **1.98+** (edition 2021), Visual Studio C++ build
  tools + Windows SDK. Node.js is no longer required. The floor is 1.98
  because the GPUI stack uses `Option::map_or_default`, stabilised in 1.98.0.
- **The app icon is compiled into the executable.** `icons/icon.ico` is embedded
  as a Windows resource, so the `.exe`, the Start-menu shortcut and the installed
  application show the YAScreenClipper icon instead of the generic Windows one. The
  NSIS installer carries the same icon.
- **New app icon.** A record button with a clipped progress ring replaces the
  neon play triangle in the executable, tray and installers. The source artwork
  is `icons/app_icon.jpeg`; the PNG, ICO and ICNS files next to it are generated from it.
- **The deck's numbers can be trusted.** A frame the encoder turned away used to
  count as recorded; it now shows under DROPPED. CAPTURE includes repeats of a still
  screen, so the new row NEW FRAMES says how many frames per second showed something
  new. ENCODE is the median and the 99th percentile of the last few hundred frames,
  where an average since arming hid stutter. The log says how long each part of a
  save took, and with `RUST_LOG=yascreenclipper=debug` it gets a summary every
  minute while armed.

### Fixed

- **Hardware encoders no longer log “Catastrophic failure”.** Async Media
  Foundation transforms are now asked for output only after a
  `METransformHaveOutput` event, and `E_UNEXPECTED` is treated as “nothing to
  hand over yet” instead of a fatal drain error.
- **Colour conversion uses the surface DXGI actually returns.** `DXGI_OUTDUPL_DESC`
  can advertise `R16G16B16A16_FLOAT` while the duplicates are plain BGRA8 (seen on
  a 10-bit NVIDIA desktop): the video processor was built for FP16, so every
  input view failed with `E_INVALIDARG` — the `color convert failed` log spam —
  or, after the input-support check was added, arming failed outright with
  “the GPU video processor cannot read DXGI_FORMAT(10)”. The converter is now
  built from the first real frame instead of the mode description, and rebuilt
  in place if the format changes. Frames with `AccumulatedFrames == 0` (the
  first frame after arming is one, and it carries an empty FP16 surface) are
  skipped. If a surface really is 16-bit float, it is copied to BGRA8 by a
  full-screen shader pass first, because several GPUs (including NVIDIA) accept
  FP16 only as a video-processor *output* format. The RGB/YUV range bits were
  also corrected, and an unreadable surface format reports itself instead of a
  bare HRESULT.
- **Window controls stay clickable.** `ShowWindow`, `SetForegroundWindow`,
  `SetWindowPos` and `ShellExecuteW` dispatch window messages *synchronously* —
  `WM_NCHITTEST` among them. They were called from inside entity updates (tray
  click, save-time raise, settings save, close-to-tray), so GPUI's window
  procedure re-entered while the `App` was mutably borrowed and logged
  `RefCell already borrowed: attempted mutable App borrow` at
  `hit-testing window controls`. That message's hit test then returned nothing,
  which is also the best explanation for the earlier "click twice to hit a
  button" reports. Handle work now goes through `platform::win32::defer`, which
  runs it from a spawned task — between message dispatches, where no borrow is
  held.
- **Microphone capture works with strict drivers.** The mic endpoint was opened
  with `AUDCLNT_STREAMFLAGS_EVENTCALLBACK` but no event handle, which makes
  `Start` fail with `AUDCLNT_E_EVENTHANDLE_NOT_SET` on some drivers. Capture is
  polled, so the flag is gone. When the default endpoint is missing or disabled
  the code now tries every active device, and privacy/exclusive-use failures
  explain how to fix them.
- **Clipped audio no longer crackles when the microphone is enabled.** The −3 dB
  mix pad for the system audio was only applied on polls where a microphone
  packet happened to arrive in the same 8 ms window, so the game audio level
  flipped between 100 % and 71 % at up to 125 Hz — an audible sizzle/buzz
  under every clip. The pad is now fixed for the session and applied to every
  sample of its source, while the mixer keeps sample alignment and never drops
  a mic tail.
- **Audio and video now share one clock epoch.** The audio thread inherited the
  epoch from when the app *process started* while the capture thread created its
  own at arm time. Every audio sample was therefore stamped as many minutes in
  the future as the app had been running, which stopped the ring from ever
  evicting audio, started clips with silence and let the audio track run past
  the video. Arming now re-anchors one shared QPC epoch for both threads, and
  the muxer drops audio that falls outside the video instead of stacking it on
  timestamp 0.
- **24-bit and 32-bit integer audio is decoded instead of silenced.** 24-bit
  mix formats (USB DACs, AVRs, TVs over HDMI) fell into the decoder's “unknown
  encoding” branch and produced digital silence. Both are now converted to the
  float mix.
- **Audio timestamps can no longer duplicate.** The AAC MFT can emit zero
  payloads while priming or more than one while catching up; output frames are
  now numbered independently (strictly increasing, gaps preserved), and encode
  failures are logged instead of silently swallowed.
- **Bitrate/FPS/codec/GOP changes now actually reach the encoder.** They are
  baked into the Media Foundation transform when the engine starts, so editing
  them used to persist the value but leave the running encoder untouched (the
  deck still claimed “Applied immediately”). Saving one of those fields while
  armed now restarts the encoder automatically (serialised, with the status
  line reporting the result); while disarmed, the UI says it applies on the next
  arm. Changing the output folder is now applied to the running engine live.
- **Rate control, GOP length and CQ quality are configurable.** The old encoder
  hard-coded CBR, a 1-second key-frame interval and the driver's default quality
  target, which made low-bitrate captures look soft. Settings now exposes CBR /
  VBR / CQ, a 1/2/5-second GOP, and a CQ target (70/80/90/95), persisted as
  `rateControl`, `gopSeconds` and `qualityLevel` with backward-compatible
  defaults.
- **Automatic clean-up only deletes clips the app made.** "Delete older clips at
  launch" used to remove every old mp4, mkv and mov up to two folders below the
  output folder, including personal videos and favourites. It now needs the
  generated `YAScreenClipper_<date>_<time>.mp4` name and skips favourites.
  Renamed clips are kept. If `clip_meta.json` can't be read, nothing is deleted.
- **A damaged `settings.json` is no longer wiped.** The original is kept as
  `settings.json.bad` and the status line says so. A file that exists but can't
  be read is never written to, a missing key falls back to its own default
  instead of resetting everything, and a normal launch no longer rewrites the
  file. Settings and clip metadata are saved through a temporary file, so a crash
  while saving can't damage them.
- **Privacy mode covers audio and the first seconds after arming.** Microphone
  and system audio used to stay in memory while capture was paused, and the pause
  took about 6 seconds to start after launch. The gate is now set before the
  engine starts and checked where packets are stored, for audio and video. Audio
  no longer grows without limit when there is no video.
- **A longer buffer takes effect while armed.** The memory limit stayed at the
  size of the old buffer, so going from 60 s to 300 s held only about 95 s.
- **Hotkeys recover from a conflict at startup.** Each one is registered on its
  own, so losing one combo no longer disables both. The status line names the
  combo that failed, and choosing a new one (or the same one again) registers it
  without a restart. Rebinding used to report success and do nothing.
- **The app can't become unreachable.** Closing the window hides it only when the
  tray icon exists; otherwise it quits. Starting the app a second time shows the
  running copy instead of starting another recorder.
- **Arm, disarm, restart and quit no longer overlap.** The engine handles them one
  at a time and reads the settings when each one's turn comes, so quick bitrate
  changes always end on the newest value and a queued restart can't re-arm a
  disarmed buffer. Quitting lets a running save finish and gives up on a stuck
  encoder after 5 seconds.
- **Auto-save and arming at launch take turns with everything else.** Both used to
  start even while a save or restart was running. Several encoder changes in a row
  now lead to one extra restart instead of one each. A failed auto-save, and a
  buffer that could not be armed at launch, are now shown on the status line.
- **"Launch at startup" starts hidden, as it says.** Signing in used to open the
  window. It still opens if there is a start-up problem to show, or no tray icon to
  open it with. An existing startup entry is updated the next time the app runs. If
  the buffer can't be armed at launch, a notification says that nothing is being
  recorded.
- **"Play a sound on save" plays a sound.** Nothing read the setting since the
  migration. It is on by default and uses the Windows notification sound. With
  system audio captured, the chime can be heard in the next clip.
- **Showing the deck keeps it maximised.** Opening it from the tray used to restore
  a maximised window to its normal size.
- **Saving no longer decodes a thumbnail.** Nothing displayed it.
- **Pressing a hotkey while recording a new one no longer triggers it.** Windows
  hands a registered combo to the app before the window sees it, so choosing the
  current combo saved a clip and left the badge waiting.
- **ECO survives re-arming and settings changes.** Both used to restore the full
  buffer while ECO was active. ECO also works again after being switched off and
  on. The 30 fps cap is gone: it was calculated but never applied.
- **A rejected settings change leaves nothing behind.** If a hotkey, the startup
  entry, the output folder or the save fails, the whole change is undone. Parts of
  it used to stay in memory and could be saved later.
- **A failed save no longer leaves the deck on SAVING**, and stopping the buffer
  during a save no longer shows it as armed afterwards.
- **Recording no longer leaks graphics memory.** Every recorded frame left a small
  graphics object behind, 216,000 an hour at 60 fps, and those kept old textures in
  memory after a resolution change or a lost device.
- **Recording can't get stuck waiting for the encoder.** On a busy PC the capture
  thread could wait for a signal it had already received. Recording then stopped,
  and so did disarming. It now waits two frames at most, and a frame that isn't
  taken in that time counts as dropped.
- **Two frames can't mix in the recording.** The encoder could still be reading a
  frame while the next one was written over it. A frame now stays untouched until
  the encoder has released it. A still screen is no longer converted again for every
  frame, which leaves more of the GPU to the game.
- **Choosing what is already selected no longer empties the buffer.** Clicking the
  current FPS, codec or another encoder setting restarted the encoder all the same.
  It now restarts only when something really changes.
- **Changing the bitrate restarts the encoder once.** Typing `30000` started it at
  3000 kbps on the way, and every click on − or + restarted it. The new value is
  now applied when it has stayed the same for a moment, or when you leave the field.

### Deferred (documented regressions, tracked for follow-ups)

These shipped in 1.4.2 and are **not** in this build. Their settings and engine
code are retained so a later plan can restore them without a migration.

- **REC HUD / overlay** — no always-on-top control panel. `hud_enabled` and
  `hud_position` are still persisted and inert.
- **Video playback, trimmer, split-at-playhead, PNG snapshot and GIF export** —
  "Open clips folder" in the tray menu is the way to the clips. `split_at_seconds`
  and its tests are retained, as is the engine's `trim_stream_copy`/GIF code.
- **Per-game profile editor and the profile auto-switch loop** — profiles are
  still seeded, persisted and applied through the same code path, but there is no
  editor UI.
- **STATS tab** — telemetry lives on the capture card and in the settings footer.
- **Onboarding overlay.**
- **Signed auto-updater** — the app still probes `latest.json` and opens the
  Releases page, but does not download or install.

### Removed

- `src/` (React/TypeScript), `index.html`, `vite.config.ts`, `tsconfig.json`,
  `package.json`, `package-lock.json`.
- `tauri.conf.json`, `capabilities/`, `gen/` and the Tauri shell
  (`src/{lib,commands,hotkeys}.rs`), plus `build.rs`'s `tauri_build` call (the
  DPI manifest and Media Foundation delay-loads stay).
- The crate moved from `src-tauri/` to the repository root: with the frontend
  gone there is nothing left for that directory to separate, so `cargo build`,
  `cargo test` and `cargo packager` now run from the root and the icon set
  lives in `icons/`.
- The clip library: scanning, thumbnails, the probe cache, renaming, deleting,
  tags and editing favourites. It has no UI since the migration and is not coming
  back. Favourites already in `clip_meta.json` still protect clips from automatic
  clean-up, and the app never writes that file.
- Dependencies: `tauri`, all `tauri-plugin-*`, `tokio`, `base64`.
- The `headless-sim` feature, its synthetic capture backend and the non-Windows
  platform stubs. The crate now builds for Windows only.

### Fixed along the way

- **A hotkey conflict can no longer stop the app from opening.** If the OS
  refused the accelerator (another app already owns `Alt+C`), the app used to
  retry the very same combo and panic when that failed too. It now stays open:
  the deck buttons and the tray menu still work and the user can rebind.
- **The global-hotkey tests no longer touch the OS.** Registering a global
  hotkey is exclusive per process, so the tests that exercised the real
  manager could collide with each other. The registration logic now sits behind
  a small trait, and the tests drive a recorder - which also lets them assert
  the "register the new combo before releasing the old one" ordering.
- The library's "all games" filter no longer matches nothing (a filter bug found
  while porting `galleryState` to Rust).
- The first auto-save-on-game-exit no longer waits out a cooldown measured from
  process start.
- ECO no longer re-applies an unchanged buffer every poll when the configured
  buffer is already at or below the ECO length.

### Tests

- **236 Rust unit tests**, up from 8: the frontend Vitest suites that still apply
  were ported (privacy-gate hysteresis, ECO decision + hysteresis,
  `split_at_seconds`), plus new tests for the accelerator formatter, autostart
  command line, CF_HDROP edge cases, save-gate reasons, telemetry formatting and
  the hotkey registration ordering.
- The ring buffer moved from `media/recorder.rs` to `media/ring.rs` and has tests
  for the first time.
- What the app does moved from the window (`ui/deck.rs`) to `controller.rs`, which
  has no UI types, so overlapping operations are tested without a window.
- CI fails on clippy warnings. The existing ones are fixed.
- A release is one choice: major, minor or patch. The workflow bumps `Cargo.toml`
  itself, and only commits and tags once the build succeeded.
- Releases build faster. The tests run next to the build instead of before it,
  and `cargo-packager` comes from a cache that CI keeps filled.

## [1.4.2] - 2026-08-11

### Added

- **🖥️ The overlay is now a real control panel** — stays on top of games reliably (`SetWindowPos(HWND_TOPMOST)` after show + a 2 s re-assert in the stats heartbeat, which fixes WebView2 silently dropping the topmost style), is **draggable** anywhere on its surface, and its position **persists across launches** (`settings.hudPosition`, saved throttled on move and exactly on hide).
- **⎙ SAVE from the overlay** — save the instant replay without alt-tabbing: behaves like the hotkey (the deck is never raised, no trimmer opens) with `SAVING… / ✓ SAVED / ✕ FAILED` feedback, dimmed with an explanatory tooltip while the buffer is disarmed or privacy mode is active.
- **▶ ARM / ■ STOP from the overlay** — arm with the persisted capture settings or stop the buffer, no need to open the deck. The HUD now stays up whenever enabled (STANDBY state when disarmed) so it doubles as a control panel; tooltips show your real rebound hotkeys.
- **ℹ️ Richer pill** — live `buffered/total` seconds, `resolution@fps` and the configured `bitrate` (`· 12Mb/s`, new `bitrate_kbps` in engine stats), plus a 🔒 PRIV chip while privacy mode is paused.
- **🎞️ GIF quality overhaul** — each frame now gets its own **frame-accurate 256-colour palette** (per-frame NeuQuant local colour table) instead of one global average, so GIFs keep their colours and the dithering noise mostly disappears. The global palette pool/sample was bumped for the header.

### Removed

- **ECO simulation** — the SIMULATE battery/RAM buttons and injection are gone; the live battery/RAM telemetry row in Settings stays.

## [1.4.1] - 2026-08-11

### Added

- **📦 Batch library management** — multi-select mode (plain click, Ctrl-click, Shift-click ranges and an ALL button) with a contextual bar: favourite / unfavourite, add / remove tags, copy paths as a file drop and bulk delete. Selections span pages and survive through the virtualised grid.
- **🌿 Adaptive capture (ECO)** — when battery is low or free RAM is tight, the rolling buffer shrinks to a preset (30 s) with an fps cap and restores itself as soon as conditions clear, live on the running engine (the persisted setting is never touched). Settings shows a live battery/RAM telemetry row and **SIMULATE BATTERY 15% / SIMULATE LOW RAM** buttons so the whole loop is testable on a desktop.
- **🎞️ GIF export** — the trimmer exports the selection as an animated GIF (160–720 px, 5–30 fps) straight from the clip via Media Foundation + pure-Rust encoding: no ffmpeg, no temp files, two-pass bounded memory.
- **⚡ Probe cache + lazy thumbnails** — the gallery scan keys on (size, mtime) in a persistent cache (`probe_cache.json` in AppData), so a library of thousands of clips rescans as a stat-call walk instead of opening Media Foundation per file. Orphaned entries are pruned and the cache saves atomically (temp-file + rename). Thumbnails decode lazily per visible card with a capped LRU cache.
- **📜 LOAD MORE pagination + infinite scroll** — the gallery renders clips in pages of 60 with a **LOAD MORE · +N / LOAD ALL** fallback row, and auto-loads the next page as you scroll near the bottom (IntersectionObserver sentinel, 480 px pre-load). The page resets when the filter/sort set changes; batch selection still works across unloaded pages.

### Fixed

- **GIFs looked smeared and banded** — bilinear resampling replaces nearest-neighbour and Floyd-Steinberg dithering (NeuQuant's O(1) lookup on the export path) kills the banding on gradients; the palette is sampled from more frames.
- **GIF toast reported wrong numbers** — the export confirmation now shows the real playback fps (100/delay), duration, frame count and file size.
- **The REC HUD appeared inside clips** — the overlay window is excluded from screen capture via `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`, so gameplay clips never contain it.

### Tests

- Suite grown to **36 Rust + 61 frontend** (97 total): GIF pixel math (bilinear blends, dithering bounds), probe-cache mechanics (miss persists, hit without rewrite, re-probe on change, orphan pruning, atomic save), ClipMetaStore batch methods, windowing math, privacy-gate and ECO hysteresis.

## [1.3.1] - 2026-08-11

### Performance

- **⚡ Virtualised clip gallery** — the grid now only mounts the rows near the scroll viewport (windowed rendering with an overscan buffer), so a library with thousands of clips keeps a viewport-full of cards in the DOM instead of thousands of `<img>`/`<video>` nodes. The windowing math lives in a pure, unit-tested module (`src/hooks/useVirtualGrid.ts`); row height is measured once and re-measured on column changes; an IntersectionObserver re-windows when the grid becomes visible again.
- **🏎️ Memoised cards + stable handlers** — `GalleryGrid` and `ClipCard` are memoised and receive `useCallback` handlers directly (the old inline lambda wrappers made the memo never hit), so the 2 s stats poll, toasts and tab switches no longer re-render the whole gallery. `deleteClip` reads `activeClip` through a ref to stay referentially stable.
- **🖼️ Lazy/async thumbnails** — gallery thumbnails decode off the main thread (`decoding="async"`, `loading="lazy"`) and hover handlers are stable `useCallback`s.

### UX

- **🔄 Gallery scroll restored** — opening a clip remembers where you were and closing the trimmer puts the scroll exactly back, even after a trim/split refreshed the list. The gallery is scroll-locked while the modal is up (the overlay is its own scroll container, so the trimmer stays reachable on short windows).
- **💾 Gallery view persists across restarts** — query, game filter, favourites-only, audio-only, tag filter, sort key and compact mode are saved to localStorage and restored on launch (`src/lib/galleryState.ts`, sanitised per-field, corrupt blobs fall back to defaults). A persisted filter pointing at a game/tag that no longer exists falls back gracefully instead of showing an empty library.

### CI

- **🛡️ CI gates every PR and release** — new `ci.yml` runs `tsc --noEmit`, `vitest` and `vite build` (frontend job) plus `cargo test` (Rust job) on every pull request and push to main, with per-branch concurrency. The release workflow now also runs typecheck + unit tests before publishing — a PR with compile errors can no longer pass (SonarCloud alone was not enough).

### Tests

- Test suite grown from 20 to **43** (8 Rust + 35 frontend): 14 windowing-math tests (`computeVisibleRows`, column/breakpoint and gap helpers) and 9 gallery-state persistence tests (sanitisation, round-trip, corrupt storage).

## [1.3.0] - 2026-08-10

### Added

- **🛡️ Privacy mode** — with *Privacy mode* on, capture pauses whenever **no game has focus**: the ring buffer is cleared and the engine stops feeding the encoder, so clips can only ever contain gameplay. The gate turns on at startup, when the setting changes, and live via the foreground poll; the deck shows 🔒 *PRIVACY PAUSED* while active. Saving (hotkey / UI / tray) while paused shows a clear explanation instead of a bare "empty buffer".
- **🎚️ Game/mic mix balance** — two new sliders (*Game audio %* / *Microphone %*, 0–100) in Settings → Capture Engine, applied per-source in the audio mixer **live, without an engine restart**. The default is byte-identical to the old fixed −3 dB mix.
- **⭐ Favourites + manual tags** — star any clip from its card or the trimmer (gold ★ badge), and add custom tags (`#clutch`, `#fails`…) in the trimmer. New ★ FAVS filter and clickable tag chips in the library. All metadata lives in a private local sidecar (`clip_meta.json` in AppData) — no cloud, no telemetry.

### Fixed

- **Privacy mode could block Alt+C mid-match** — games running elevated or behind anti-cheat deny `OpenProcess` from a non-admin YAScreenClipper, so the game was "not detected" and privacy stayed paused (empty ring + blocked saves). Foreground detection now resolves the exe through a **process snapshot** (`CreateToolhelp32Snapshot`) that needs no handle to the target, and the gate flipped to an **optimistic default**: pause only when the foreground is positively YAScreenClipper or the desktop — a failed query keeps recording so Alt+C never breaks.
- **Split at playhead was flaky** — two back-to-back Media Foundation trim sessions raced startup/shutdown and failed in bursts. Splitting now runs as **one native task** (probe duration, two sequential stream-copy trims with a beat between sessions); a failed split cleans up both half-files so no stray `.mp4` lingers.
- **App sluggish with privacy on** — the 2 s foreground poll could flap the gate and wipe the ring buffer repeatedly. The gate now has a **5 s hysteresis window**: a quick alt-tab or detection blip never pauses, clears or spams toasts; turning privacy off un-gates immediately.

### Tests

- First unit-test suite: **8 Rust tests** (`cargo test`) for the split policy (`split_at_seconds`) and collision-free trim naming (`suggested_trim_path`), plus **12 frontend tests** (`npm test`, new vitest setup) for the privacy-gate hysteresis state machine and the optimistic foreground default.

## [1.2.0] - 2026-08-09

### Added

- **🏷️ Clips tagged with their game** — every save is tagged with the game in the foreground (`cs2`, `eldenring`...). The tag survives restarts because it is derived from the clip's folder, no sidecar files. The gallery gains a per-game **filter dropdown** and each card shows a game badge.
- **📁 Per-game folders** — with *Organize clips by game* on, clips land in `Videos/YAScreenClipper/<game>/`. The library scan is recursive, so old root clips and new sub-folder clips appear together. Stats and cleanup cover the whole tree.
- **📊 Stats dashboard** — a new **STATS** tab: total clips, storage used, this-week counters, games tagged, plus a per-game breakdown with bytes bars.
- **🖥️ On-screen REC HUD** — an always-on-top, click-through indicator (● REC · buffered seconds) pinned to the corner of the screen while the buffer is armed. Toggle in Settings → Workflow.
- **✂️ Split at playhead** — the trimmer can cut a clip in two at the current frame (two stream-copy trims, no re-encode) with the new **SPLIT AT PLAYHEAD** button.
- **💾 Auto-save on game exit** — when the focused game closes or loses focus (10 s minimum focus, 60 s cooldown), the last 30 s are saved automatically and tagged with the game that just left.

### Fixed

- **Audio capture retries + visible errors** — games holding the audio device in *exclusive mode* made the WASAPI loopback fail with `AUDCLNT_E_DEVICE_IN_USE` and YAScreenClipper would silently record clips with no audio track. The audio thread now retries every second until the device is free, and the real reason is surfaced on the deck (red *WASAPI loopback* stage in the pipeline + toast on change).
- **Alt+C no longer steals focus from games** — saving with the hotkey used to raise and focus the YAScreenClipper window, which minimised or paused fullscreen-exclusive games. Now, when a game has focus, the save happens without touching the window and is confirmed with a native Windows toast (toasts don't steal focus). Auto-saves and tray saves never open the trimmer either.

## [1.1.3] - 2026-08-09

### Added

- **Three-tab navigation** — the side rail is now PIPELINE · PROFILES · SETTINGS. The capture profiles moved to their own tab, so Settings no longer scrolls forever.
- **Quick profile switch in the deck** — one-click profile chips (Default / Competitivo / Cine) under the GAME · PROFILE indicator, no Settings needed.
- **Native notification on auto profile switch** — Windows toast when the foreground game changes your capture profile (manual applies stay quiet).
- **Launch at startup** — Settings → Workflow: start YAScreenClipper hidden to tray at Windows sign-in (registry Run key, kept in sync with the setting).
- **Auto cleanup** — Settings → Workflow: delete clips older than 7/14/30/60 days at every launch to keep the folder tidy.

## [1.1.2] - 2026-08-09

### Added

- **Per-game capture profiles** — make a few generic presets (e.g. *Default*, *Competitivo* with a short buffer, *Cine* with HEVC + long buffer) and map foreground games to them. The buffer window applies live the moment a profile is applied; fps, bitrate and codec apply on the next engine start.
- **Auto-switch by foreground game** — with the toggle on, YAScreenClipper watches which window has focus and applies the mapped profile automatically (2 s poll, anti-flap cooldown). Unmapped games and the desktop fall back to the *Default* profile. Focus detection is a single cheap Win32 query (`GetForegroundWindow` + process image name), polled off the main thread.
- **Game mapping editor** — Settings → CAPTURE PROFILES: add/rename/delete profiles, and map any executable (e.g. `cs2.exe`) to a profile. The deck shows the current **GAME · PROFILE** chip at a glance.

## [1.1.1] - 2026-08-09

### Added

- **Session counter** in the Instant Replay panel: clips + bytes saved during the current run.
- Release pipeline now ships the **portable exe** on every release (`YAScreenClipper_vX.Y.Z_Portable.exe`).

### Fixed

- CI release creation permission (`contents: write` at job level) so the pipeline can publish releases automatically.

## [1.1.0] - 2026-08-09

### Added

- **Automatic updates via GitHub Releases** — signed installers (`.sig` + `latest.json`), checked on demand from Settings → About & Updates or silently at launch, with a one-click download & install + restart flow. Still no background updater service.
- **Custom hotkeys** — click the hotkey badge in Settings and press any new combination. Both the *save* (default `Alt+C`) and *arm/disarm* (default `Alt+Shift+C`) shortcuts rebind live and persist across restarts. Combos without a modifier are rejected (Windows reserves bare keys for typing).
- **HEVC (H.265) codec** — new toggle in Settings. Roughly halves file size while keeping hardware encoding (NVENC/AMF/QSV); applies on engine restart.
- **Open in external player** — new `▶` button on gallery cards and in the trimmer to play a clip in your default media player.
- **Rename clips** — inline rename in the trimmer (the header filename becomes editable).
- **PNG snapshots** — `◉ SNAPSHOT PNG` in the trimmer captures the current frame (hardware decode) into the YAScreenClipper output folder.
- **Gallery sort & filters** — sort by newest/oldest/largest/smallest/longest/shortest, an `♪ AUDIO` filter, and a `▦ COMPACT` grid view.
- **Clear library** — `✕ CLEAR` removes every clip with an explicit confirmation dialog.
- **Save confirmation sound** — the `playSaveSound` setting now actually works: a short locally-generated shutter blip on every flush.
- **Always-on-top** — pin the control deck above full-screen games from Settings.
- **Flush statistics** — the Instant Replay panel tracks last / average / best flush latency for the session.
- **First-run onboarding** — a dismissible overlay teaches the two hotkeys and the output folder on first launch.
- **Check for updates** — manual `RELEASES ↗` button in Settings opens the GitHub Releases page. Still zero background updater, zero telemetry.

### Fixed

- Hotkey validation at startup prevents a corrupt `settings.json` from registering dangerous bare-key shortcuts.
- `Settings` deserialization is now forward-compatible (`#[serde(default)]` on new fields), so existing `settings.json` files survive the upgrade.

## [1.0.0] - 2026-07-20

### Added

- Sub-50 ms instant replay flush (`Alt+C`) from a GPU-encoded rolling ring buffer.
- DXGI Desktop Duplication + Direct3D 11 capture with hardware H.264 MFT encoding (NVENC / AMF / QSV).
- WASAPI system audio loopback + microphone mixing, AAC-LC 48 kHz on a unified QPC clock.
- Key-frame stream-copy trimmer (lossless, no re-encode).
- Tray icon with Capture / Show / Folder / Quit menu.
- Gallery with hover-preview, copy-to-clipboard (CF_HDROP), reveal-in-Explorer and delete.
- Single portable binary, no account, no telemetry, no background updater.

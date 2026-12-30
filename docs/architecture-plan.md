# Architecture plan

Written 2026-12-30 against commit `53ababf`. Line numbers refer to that commit.

The basic design stays: a synchronous engine, pure policy code, one GPUI window. The main problem is shared state with no clear owner. The live buffer length, the engine lifecycle and the settings each have several writers, and most of the bugs below come from that.

| Phase | Goal | Depends on |
| :--- | :--- | :--- |
| 1 | Fix the six bugs that lose data, break privacy or strand the user | – |
| 2 | Give the engine one owner for lifecycle and config | Phase 1 |
| 3 | Define what counts as a game | Decisions 1 and 2 |
| 4 | Move orchestration out of `Deck` | Phases 2 and 3 |
| – | Housekeeping, any time | Decision 3 for one item |

Finish phase 4 before restoring the HUD or trimmer. Both would add more writers to the same state.

## Decisions

All three were settled on 2026-12-30, each as recommended.

1. **How do we decide that an app is a game?** Recommended: a user override first, then a built-in list of common non-games, then whether the window fills its monitor.
2. **What should privacy mode do when it can't tell?** Today it keeps recording, so that `Alt+C` still works in a game it failed to detect. Recommended: keep that when the foreground query fails, but pause for any app we can identify and don't classify as a game.
3. **Is the clip library coming back?** Its UI is gone and the changelog doesn't list it as deferred, but the `AppState` methods behind it remain. Recommended: delete them if not. The trimmer, GIF and profile code is listed as deferred, so it stays either way.

## Phase 1: fix the bugs

Code written 2026-12-30. The Windows checks listed under "Done when" are still open.

### 1.0 Move the ring buffer into its own module

- [x] Move `RollingRingBuffer`, `EncodedPacket`, `TrackKind` and `ring_cap_mb` from [recorder.rs](../src/media/recorder.rs#L315) to `src/media/ring.rs`, with no behaviour change.
- [x] Add tests for current behaviour: eviction by whole GOP, snapshots starting on a key frame, and only the newest generation being kept.

`recorder.rs` has no tests today, and 1.3 and 1.4 both change this code.

### 1.1 Retention deletes videos the app didn't create

[cleanup_old_clips](../src/state.rs#L272) permanently deletes every old mp4, mkv and mov up to two folders below the output folder, and ignores favourites. It is off by default.

- [x] Only delete files whose name matches the generated `YAScreenClipper_<date>_<time>.mp4` pattern.
- [x] Skip clips marked as favourites in `clip_meta.json`.

Renamed clips and old `ClipFlow_*` clips are then kept forever, which is the safer mistake.

**Done when** a test folder with an old personal video, an old favourite and an old generated clip loses only the generated clip.

### 1.2 Settings can be wiped

[load](../src/settings.rs#L291) returns defaults on any read or parse error, and [AppState::new](../src/state.rs#L55) immediately saves them over the original. [save](../src/settings.rs#L302) isn't atomic, so a crash while saving can cause exactly that parse error.

- [x] Add one atomic write helper (temp file, then rename) and use it for `settings.json` and `clip_meta.json`. `ProbeCache::save_to` already works this way.
- [x] If parsing fails, keep the original as `settings.json.bad` and tell the user.
- [x] Use defaults silently only when the file doesn't exist. For any other read error, don't write.
- [x] Give the remaining fields serde defaults, so one missing key doesn't reset everything.
- [x] At startup, save only if seeding the profiles changed something.

Field names, defaults and clamps must not change.

**Done when** tests cover a truncated file, a missing key and an unreadable file, and none of them loses the original.

### 1.3 Privacy mode keeps capturing

- After launch, the gate takes about 6 seconds to apply.
- The [audio thread](../src/media/audio.rs#L908) never checks the gate, so microphone and system audio keep going into memory.
- With no video in the ring, audio is never evicted. A simulation with continuous audio grew by 88 MB per hour and passed the byte cap.

Tasks:

- [x] Check the gate while holding the ring lock, for both audio and [video](../src/media/recorder.rs#L2648) pushes. This also stops a frame already being encoded from landing just after the ring is cleared.
- [x] Keep encoding audio while gated and discard the output. Audio timestamps come from a frame count, so skipping frames would put later audio out of sync.
- [x] Limit audio to the buffer window even when the ring holds no video.
- [x] If privacy mode is on, set the gate before the engine starts.
- [x] Until phase 3, change the [setting's description](../src/ui/settings.rs#L544) to say it pauses on the desktop and in YAScreenClipper. It currently promises that clips never contain the desktop, but browsers and chat apps are still recorded.

**Done when** ring tests show nothing is stored while gated and audio-only growth is bounded. On Windows, a clip saved after the gate lifts must have audio and video in sync.

### 1.4 Longer buffers don't take effect while armed

[set_window](../src/media/recorder.rs#L366) changes the time window but not the byte cap, which is set when the engine starts. Running the current code at 12 Mbps:

| Armed at | Changed to | Actually held |
| ---: | ---: | ---: |
| 15 s | 60 s | 23 s |
| 30 s | 120 s | 47 s |
| 60 s | 300 s | 97 s |

- [x] Recalculate the cap in `set_buffer_seconds` from the new length and the current bitrate.

**Done when** a test for each row holds the full requested length.

### 1.5 Hotkeys can't recover from a startup conflict

If another app owns either combo, [install](../src/platform/hotkeys.rs#L398) fails for both and the app continues with no hotkey manager. [rebind](../src/platform/hotkeys.rs#L445) then skips the OS call and reports success, so the new combo does nothing until restart.

- [x] Keep the manager alive when a registration fails, and register each action independently.
- [x] Track whether each action is really registered. Rebinding must register the new combo even if the old one never was, and choosing the same combo again must retry.
- [x] Return an error from `rebind` if there is no manager and the new binding is a keyboard combo.
- [x] At startup, name the combo that failed in the status line.

Several existing tests expect `rebind` to succeed without a manager. Switch them to the recorder used by the `swap_binding` tests.

**Done when** recorder tests cover one combo being taken at startup, then rebound successfully.

### 1.6 The app can become unreachable

[Closing the window](../src/app.rs#L178) hides it even if the tray icon failed to load. Nothing prevents a second copy from running, so relaunching starts another recorder that competes for hotkeys and settings.

- [ ] Hide on close only when the tray icon exists. Otherwise close normally, and confirm that this quits the app and stops the engine.
- [x] Take a named mutex at the start of `app::run`, before `AppState::new` writes any settings.
- [x] Have a second launch tell the first to show its window, then exit.

**Done when** checked by hand on Windows, including a run with tray creation forced to fail.

## Phase 2: one owner for the engine

Code written 2026-12-30. The Windows checks listed under "Done when" are still open.

### 2.1 Lifecycle lock

`restart_lock` is in `AppState`, and arm, disarm and quit bypass it. [restart_replay_buffer](../src/state.rs#L113) also reads its config before taking the lock, so an older edit can win.

- [x] Move the lock into `CaptureEngine`, covering start, stop and restart.
- [x] Read the config after taking the lock.
- [x] Give shutdown a time limit. Quit waits for the capture thread on the UI thread, and that thread can block while [waiting for an encoder event](../src/media/recorder.rs#L2065).

### 2.2 One effective config

Settings, ECO and engine start all write the live buffer length. Re-arming or restarting while ECO is active restores the full buffer, and [EcoRun](../src/runtime/eco.rs#L46) doesn't notice.

- [x] Add a pure function that builds the `RecorderConfig` from the settings and whether ECO is active.
- [x] Use it on arm, restart, settings changes and ECO changes. Remove `applied_buffer`.
- [x] Remove the parameters from `start_replay_buffer`, and stop it saving settings.
- [x] Either apply the ECO fps cap or remove it. It is calculated today but never used.

### 2.3 All-or-nothing settings updates

[update_settings](../src/state.rs#L366) edits live settings before steps that can fail, so a rejected change can remain in memory and be saved later.

- [x] Apply the patch to a copy, save it, then swap it in.
- [x] Undo hotkey and autostart changes if a later step fails.
- [x] Pass the hotkey action explicitly. [Deck](../src/ui/deck.rs#L516) currently guesses it by comparing the old combo.

### 2.4 Reliable engine state

[flush_to_disk](../src/media/recorder.rs#L868) restores the previous state when it finishes. If the engine stopped during the save, the UI can show it as armed. If the save fails, the state stays on `Flushing`.

- [x] Track flushing as a separate flag that is always cleared.

**Phase 2 is done when** tests cover ECO followed by a re-arm, a failed patch leaving settings unchanged, and a failed save. Rapid bitrate changes and quitting mid-save need checking on Windows.

## Phase 3: define a game

Code written 2026-12-30. The window measurement still needs a check on Windows with real games: exclusive fullscreen, borderless, elevated, and a second monitor.

Today only Explorer and YAScreenClipper itself [count as "not a game"](../src/policy/privacy.rs#L91), and that rule is written three times. Auto-save on game exit has no check at all, so it fires after leaving any app that had focus for 10 seconds.

- [x] Add `src/policy/game.rs`, a pure classifier that returns game, not a game, or unknown.
- [x] Use it for the privacy gate, the check that blocks saves in privacy mode, auto-save and per-game folders.
- [x] Keep `safe_to_raise` separate. It asks whether raising the window is safe, which is a different question.
- [x] Store user overrides in a new settings field with a serde default.
- [x] Restore the stronger privacy description once it is true. (It says "within 5 s of leaving": the gate waits that long so that a quick alt-tab doesn't wipe the buffer.)

**Done when** tests cover a browser, a borderless game, an elevated game and a failed query for each feature.

## Phase 4: move orchestration out of `Deck`

Code written 2026-12-30, with controller tests. The app itself still needs a run on Windows.

`Deck` is the view, the controller and, through `busy`, the concurrency guard. Auto-save and arming at launch bypass that guard. `platform::hotkeys` and every runtime loop import UI types.

- [x] Move `Intent` and `HotkeyAction` out of `ui::deck`.
- [x] Add a controller with no UI dependency that owns `AppState`, the hotkeys and the operation in progress.
- [x] Send every arm, disarm, save and restart through it, including auto-save and launch.
- [x] Replace `Result<_, String>` on the save path with a typed error. `Deck` currently [matches on message text](../src/ui/deck.rs#L469).
- [x] Reduce `Deck` to showing snapshots and sending intents.

**Done when** nothing in `platform` or `runtime` imports `crate::ui`, and controller tests cover overlapping operations without a window.

## Housekeeping

Done 2026-12-30. The hidden start, the save sound and the log file still need a check on Windows.

- [x] Write logs to a rotating file in `%APPDATA%\YAScreenClipper`. Release builds discard them today. Doing this early would help diagnose everything above.
- [x] Make "Play a sound on save" work, or hide it. Nothing reads the setting.
- [x] Make "Launch at startup" start hidden, as its description says. The window opens today.
- [x] Stop [creating a thumbnail](../src/state.rs#L189) on every save. Nothing displays it.
- [x] Don't run the gamepad thread unless a controller binding exists or one is being recorded. It wakes every 8 ms.
- [x] Remove the unused library methods from `AppState`, depending on decision 3.
- [x] Fix the existing clippy warnings (22 in the library), then make CI fail on new ones.
- [x] Correct the docs: `AGENTS.md` lists `library` and `thumbs` UI modules that don't exist, the README claims an update check at launch, and `settings.rs` says the app never opens a socket.

## Checking the work

- Each numbered item should be its own pull request with a changelog entry.
- The CI steps in `AGENTS.md` must pass. Tests only run on Windows, but `cargo check --target x86_64-pc-windows-msvc` works from other systems.
- Follow the test rules in `AGENTS.md`: no real user config, no real hotkeys, and no tests inside `deck.rs`.
- Changes to capture, audio, tray or hotkeys also need a manual check on a Windows machine with a real GPU.

This plan is based on reading the code, a clippy run for the Windows target, and running the ring buffer code on its own. The app and its test suite have not been run.

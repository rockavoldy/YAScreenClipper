# Performance plan

Written 2026-12-30 against commit `f61c363`. Line numbers refer to that commit.

**Nothing here has been measured on Windows yet.** The list comes from reading the code, checking it against Microsoft's API documentation, and timing the ring buffer and audio mixing on an Apple M1. The capture engine only runs on Windows, so phase 0 comes first: it makes the app's own numbers trustworthy and records a baseline.

| Item | What it improves | Basis | Effort |
| :--- | :--- | :--- | :--- |
| [0. Baseline](#phase-0-get-numbers-we-can-trust) | Everything below depends on it | – | Medium |
| [1.1 Leaked view on every frame](#11-every-frame-leaks-a-gpu-view) | Memory in long sessions | Bug | Small |
| [1.2 Repeated frames use a released surface](#12-repeated-frames-read-a-surface-we-already-released) | GPU work on still screens | Bug | Small |
| [1.3 One texture shared with the encoder](#13-the-encoders-input-can-be-overwritten-while-it-is-reading-it) | Torn frames | Bug | Medium |
| [1.4 Waiting for the encoder](#14-the-capture-thread-can-wait-when-it-doesnt-need-to) | Stalls, uncounted drops | Bug | Small |
| [2.1 Release frames later](#21-hold-each-frame-until-the-next-one-is-due) | Game FPS on fast displays | Likely | Small |
| [2.2 Idle while privacy mode pauses](#22-slow-down-while-privacy-mode-pauses-recording) | CPU and GPU on the desktop | Likely | Small |
| [2.3 No spinning between frames](#23-stop-spinning-between-frames) | CPU while recording | Likely | Small |
| [2.4 Encoder on the right GPU](#24-pick-the-encoder-on-the-gpu-that-drives-the-display) | Laptops and PCs with two GPUs | Likely | Medium |
| [2.5 GPU priority](#25-raise-gpu-priority-only-if-needed) | Capture FPS under full GPU load | Check first | Small |
| [3.1 Interleave audio and video](#31-write-audio-and-video-in-time-order) | Peak memory while saving | Check first | Small |
| [4.1 Needless encoder restarts](#41-dont-restart-the-encoder-for-nothing) | Buffer lost while changing settings | Bug | Small |
| [4.2 Events instead of polling](#42-replace-polling-with-events) | Hotkey delay, idle wakeups | Likely | Medium |
| [4.3 Smaller background costs](#43-smaller-background-costs) | Idle CPU | Check first | Small each |
| [5. Executable size](#phase-5-executable-size) | Download size | Measured | Unknown |

- **Bug:** wrong according to the code or the API documentation. Fix it whatever the baseline says.
- **Likely:** the wasted work is certain, but its size isn't. Keep the change only if the numbers move.
- **Check first:** don't start until the baseline shows the problem.

**Status, 2026-12-30:** the code for phase 0, 1.1–1.4 and 4.1 is written. It type-checks and lints for Windows, but nothing has run there yet, so no "Done when" below is met. A ticked box means the code exists.

Start with 1.1 and 4.1: both are small and certain. 2.1 is the most likely to give games more FPS, but it needs 1.2 first.

## Phase 0: get numbers we can trust

The deck's telemetry can't be used as a baseline today:

- A frame the encoder [didn't accept](../src/media/recorder.rs#L1875) returns `Ok`, so it is [counted as encoded](../src/media/recorder.rs#L2600) and never shows up as dropped.
- `capture_fps` counts repeated frames too. It stays at 60 even if the game delivers 20.
- `encode_ms_avg` and `gpu_submit_ms_avg` are averages [since the engine started](../src/media/recorder.rs#L570), which hides stutter. They also time CPU calls, not GPU work.
- `process_rss_bytes` is the working set, which Windows can trim. A leak shows up in private bytes.

Tasks:

- [x] Return from `submit` whether the frame was accepted, and count skipped, repeated and new frames separately.
- [x] Keep the last few hundred frame intervals, convert times and encode times, and report p50, p95 and p99.
- [x] Add private bytes to the stats.
- [x] Split `flush_ms` into snapshot, write and finalise, and log all three with each save.
- [x] Log a one-line summary every minute while armed, at `debug` level.
- [ ] Record the baseline below with a release build, on at least one NVIDIA machine and one with integrated graphics.

### Baseline

Record it with a build that has phase 0 but none of the fixes, or there is nothing to compare them with.

Run each scenario five times and note the median and the spread. Use the default settings (60 s, 60 fps, 12 Mbps) unless it says otherwise.

| Scenario | Measure | Result |
| :--- | :--- | :--- |
| A. Disarmed, window hidden, 10 min | CPU, wakeups per second, private bytes | |
| B. Armed, game capped at 60 fps | CPU per thread, frame interval p99 | |
| C. Armed, uncapped game on a 144 Hz or faster display | Game average and 1% low FPS, against disarmed | |
| D. Armed, still desktop | CPU, GPU 3D and video encode load | |
| E. Armed, privacy mode on, no game focused | CPU, GPU load | |
| F. Save the full buffer, 60 s at 12 Mbps and 300 s at 30 Mbps | Save time, peak private bytes | |
| G. Armed for 2 hours | Private bytes and GPU memory every 10 min | |

Tools: PresentMon for game FPS, Windows Performance Recorder and Analyzer for CPU per thread and wakeups, Task Manager for GPU engines. For G:

```powershell
typeperf "\Process(yascreenclipper)\Private Bytes" "\Process(yascreenclipper)\% Processor Time" -si 10 -o soak.csv
```

### Budgets

These are the README's own claims, plus one for games. Two of them already look doubtful.

| Budget | What we know |
| :--- | :--- |
| Under 100 MB RAM for 60 s | The ring alone holds 87 MB at 12 Mbps, which leaves 13 MB for the UI, Direct3D and Media Foundation. |
| Save in under 50 ms | The comment on `mux` estimates [about 1 GB/s](../src/media/recorder.rs#L2146), or roughly 90 ms for that buffer. `state.rs` says [hundreds of ms](../src/state.rs#L207) for 1440p. |
| Game FPS within 2% of disarmed | Proposed. Not measured. |

If the baseline misses a README claim and no item below fixes it, correct the README.

## Phase 1: fix the bugs in the capture loop

### 1.1 Every frame leaks a GPU view

[`convert`](../src/media/recorder.rs#L1331) passes `in_view.clone()` to the video processor inside a `ManuallyDrop`. Nothing drops it afterwards, and the `windows` crate doesn't do it for that struct, so each converted frame leaves one `ID3D11VideoProcessorInputView` behind. That is 216,000 an hour at 60 fps.

A view also keeps its texture alive. After a resolution change or device loss, the old textures can't be freed, and probably not the old device either.

- [x] Drop `pInputSurface` after `VideoProcessorBlt`, on success and on failure.
- [x] Release every `IMFActivate` returned by [`MFTEnumEx`](../src/media/recorder.rs#L1650). Only the array is freed today, so each engine start leaks a few.

**Done when** private bytes and GPU memory are flat in scenario G, and return to their old level after ten simulated device losses.

### 1.2 Repeated frames read a surface we already released

When nothing changed on screen, the loop converts [`last_texture`](../src/media/recorder.rs#L2488) again. That surface was released at the end of the previous pass, and [Microsoft's documentation](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-releaseframe) says it is invalid from then on. It usually works, but it isn't guaranteed to, and it repeats a conversion whose result we still have.

- [x] For a repeated frame, submit the last converted NV12 texture again and skip `convert`.
- [x] Remove `last_texture`. Before the first real frame, there is nothing to submit.
- [x] After privacy mode lifts, wait for a new frame instead of reusing one from before the pause.

**Done when** scenario D shows less 3D load and clips of a still screen look the same.

### 1.3 The encoder's input can be overwritten while it is reading it

`ColorConverter` has [one NV12 texture](../src/media/recorder.rs#L1128) and writes every frame into it. Hardware encoders work asynchronously, and [an encoder may keep the sample](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/nf-mftransform-imftransform-processinput) after `ProcessInput` returns. If it is still busy when the next frame is converted, the two can mix. The risk grows with frame rate, resolution and GPU load.

- [x] Use a small pool of NV12 textures (start with three) and reuse one only once the encoder has let go of it. `IMFTrackedSample` or `IMFVideoSampleAllocatorEx` can report that.

This costs about 5.5 MB of GPU memory per extra texture at 1440p. Do it together with 1.2, because both change who owns the texture.

Built with `IMFTrackedSample`. The pool starts at one texture and grows to eight as the encoder holds on to more. If all eight are in use, the loop leaves the new picture with Windows until one is free and counts a dropped frame. Watch for a driver that never releases its samples: every frame would count as dropped.

**Done when** a 144 fps recording of a fast-moving test pattern under full GPU load has no torn frames.

### 1.4 The capture thread can wait when it doesn't need to

[`submit`](../src/media/recorder.rs#L1873) always waits for an encoder event, even if the encoder has already asked for input. If `drain` has just consumed both the "need input" and "have output" events, nothing is left to arrive and the wait never ends. That needs the thread to be paused between submitting and draining for as long as one encode takes. It should be rare, but a game that saturates the CPU makes it more likely. Capture then stops, and so does disarming.

The other path is quieter. If only a "have output" event arrives, the frame is skipped, reported as a success, and [`force_key` is cleared](../src/media/recorder.rs#L2580), so a requested key frame can be lost.

- [x] Wait only when `pending_input` is zero. Otherwise read the queued events without blocking.
- [x] Put a limit on the wait (two frame intervals, say) and count a timeout as a dropped frame. `GetEvent` has no timeout, so this needs `BeginGetEvent` or short non-blocking checks.
- [x] Clear `force_key` only when the frame was accepted.
- [ ] Found on the way: a key frame is requested by setting `MFSampleExtension_CleanPoint` on the input. Microsoft's [encoder documentation](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder) only names `CODECAPI_AVEncVideoForceKeyFrame` for that, so the request may do nothing. The buffer would then start at the next regular key frame, up to one GOP later. Check it on Windows.

**Done when** the event bookkeeping is a separate type with tests for both cases, and dropped frames appear in the deck.

## Phase 2: cost while recording

Do phase 1 first. Items 2.1 and 2.2 depend on 1.2.

### 2.1 Hold each frame until the next one is due

The loop calls [`ReleaseFrame`](../src/media/recorder.rs#L2612) as soon as it has converted a frame. Microsoft recommends releasing [just before acquiring the next one](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-releaseframe): while we don't hold a frame, Windows copies every desktop update into the surface, including the ones we never look at.

Recording 60 fps from a game running at 240 fps could mean up to four copies per recorded frame. At 1440p that is about 3.5 GB/s instead of 0.9 GB/s, taken from the game's GPU.

- [ ] Move the release to just before `AcquireNextFrame`, and track whether a frame is held.
- [ ] Check that `AcquireNextFrame(0)` still finds a frame right after the release. If repeated frames go up in a moving game, give it a timeout of 1–2 ms.

**Keep if** scenario C improves and the number of new frames per second doesn't fall.

### 2.2 Slow down while privacy mode pauses recording

While paused, the loop [skips encoding](../src/media/recorder.rs#L2518) but still wakes, spins and acquires a frame 60 times a second. For someone who leaves the app armed all day with privacy mode on, this is its normal state.

- [ ] While paused, keep holding the current frame and check the gate every 100 ms.

Recording then resumes up to 100 ms later. That is small next to the 2 s foreground poll that lifts the pause.

**Keep if** scenario E gets close to scenario A.

### 2.3 Stop spinning between frames

The loop sleeps until 1 ms before each deadline and [spins for the rest](../src/media/recorder.rs#L2443). That is up to 6% of a core at 60 fps and 14% at 144 fps.

Rust's `sleep` already uses a high-resolution timer on Windows 10 1803 and later. Each frame also carries its real timestamp, so waking slightly late doesn't put audio and video out of sync.

- [ ] Sleep for the whole remaining time and remove the spin.

**Keep if** CPU falls in scenario B and frame interval p99 stays within 2 ms of the target.

### 2.4 Pick the encoder on the GPU that drives the display

The comment promises an encoder [on the same adapter](../src/media/recorder.rs#L1626) as the captured display, but the code [takes the first one](../src/media/recorder.rs#L1666). With two GPUs that can be the wrong one, which means either copying every frame between GPUs or failing to start.

- [ ] Use [`MFTEnum2`](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenum2) with `MFT_ENUM_ADAPTER_LUID`. `windows` 0.58 already has both.
- [ ] If that finds nothing, fall back to today's list, and try each entry instead of only the first.

**Done when** checked on a laptop with integrated and discrete graphics, with the display on each of them.

### 2.5 Raise GPU priority, only if needed

A game using all of the GPU can delay our conversion pass. `IDXGIDevice::SetGPUThreadPriority` may help, but it takes that time from the game.

**Start only if** scenario C shows capture missing frames after 2.1. **Keep if** that improves and the game's 1% low doesn't get worse.

## Phase 3: saving

### 3.1 Write audio and video in time order

[`mux`](../src/media/recorder.rs#L2250) writes all the video, then all the audio, with the sink writer's throttling [turned off](../src/media/recorder.rs#L2171). Every packet is copied into a new Media Foundation buffer. The writer may have to keep the whole clip in memory until audio arrives, which would double the app's memory during a save. With a 300 s buffer at 30 Mbps, that is another 1.1 GB while a game is running.

- [ ] Merge the two lists by timestamp while writing. Put the merge in a pure function with tests.
- [ ] If memory still peaks, try again with throttling on. That is only safe once the streams are interleaved.

**Start only if** scenario F shows private bytes rising by about the size of the clip. **Keep if** that peak falls and saving isn't slower.

## Phase 4: settings and background work

### 4.1 Don't restart the encoder for nothing

A restart takes [100–400 ms](../src/state.rs#L170) and empties the replay buffer. It happens whenever a patch [mentions an encoder setting](../src/state.rs#L574), whether or not the value changed:

- Clicking the FPS or codec button that is [already selected](../src/ui/settings.rs#L750) restarts it.
- Typing `30000` as the bitrate passes through `3000`, which is valid, so the encoder starts at 3 Mbps and then again at 30.
- Each click on the bitrate stepper restarts it too.

Tasks:

- [x] Compare the effective config before and after the change, and restart only if an encoder field differs.
- [x] Apply typed and stepped bitrates after about 600 ms without another change, or on blur.

**Done when** controller tests show no restart for an unchanged value and one restart for a burst of changes.

### 4.2 Replace polling with events

Three loops ask "anything new?" on a timer: [hotkeys and tray](../src/runtime/tray.rs#L21) every 50 ms, and a second launch every 200 ms. That is 45 wakeups a second for things that happen a few times an hour. It also delays `Alt+C` by 25 ms on average and 50 ms at worst.

- [ ] Use `GlobalHotKeyEvent::set_event_handler` and an async channel, so a press wakes the task directly. The tray already has a handler and only needs the channel.
- [ ] Wait for the second-launch event on a small blocking thread.

The main benefit is the faster hotkey. The app won't go fully idle, because GPUI keeps a thread that wakes on every display refresh, even with the window hidden.

**Keep if** the time from key press to snapshot falls. Tests must keep using the hotkey recorder, not real hotkeys.

### 4.3 Smaller background costs

Do these only if the baseline shows them in scenario A or B.

- [ ] **Stats while hidden.** The [4 Hz loop](../src/runtime/stats.rs#L19) runs with the window hidden, where nobody sees it. Pause it, and refresh once when the window is shown.
- [ ] **Foreground check.** Every 2 s it [lists all processes](../src/foreground.rs#L103) to find one name. Remember the last window, process ID and name, and look again only when the window or process ID changes. Don't remember failures.
- [ ] **Audio polling.** The audio thread [wakes 125 times a second](../src/media/audio.rs#L929). Windows 10 1703 and later support [event-driven loopback](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording). Keep a timeout, because a silent or removed device may send no events. This code has caused crackling before, so it needs a careful listening test.
- [ ] **Device loss recovery.** [`reacquire_duplication`](../src/media/recorder.rs#L2499) builds a complete graphics stack, and `continue 'outer` then [builds another](../src/media/recorder.rs#L2354). Remove the first one to shorten the gap in the recording.

## Phase 5: executable size

The README and `AGENTS.md` say about 6 MB. The published v1.0.0 portable exe is 12.1 MB, and its installer is 5.3 MB. v1.0.1, built with the current GPUI version, is no different: 11.9 MB and 5.3 MB.

- [ ] Run `cargo bloat --release --crates` on Windows to see what takes the space.
- [ ] Either remove what isn't needed or correct the number in the docs.
- [ ] Have `release.yml` print the size, and fail if it grows by more than 10% over the last release.

Keep the release profile as it is.

## Looked at, not worth doing

The timings come from an Apple M1 with the release profile's optimisation settings. Windows will differ, but not by enough to change these conclusions.

| Idea | Finding |
| :--- | :--- |
| Make the save snapshot faster | It holds the ring lock for 0.07 ms at the default settings. The largest buffer in the settings (300 s, 144 fps, 30 Mbps) takes 1.5 ms, with a p99 of 13 ms. Revisit only if saves drop frames at that size. |
| Avoid copying each encoded packet twice | Saves about 0.5 µs per frame. |
| Speed up audio mixing | Uses 0.04% of a core with system audio and microphone. |
| Clone less in the stats and settings loops | Small structs, a few times a second. |
| Move the buffer to disk | Saves memory but writes to the SSD all day. |
| Allow B-frames for smaller clips | The ring and `mux` assume packets arrive in display order. Too much change for the gain. |
| Build with `opt-level = 3` | The work that matters runs on the GPU and in Media Foundation. It would only make the exe larger. |

## How to work on this

- One change per pull request, measured alone, with before and after numbers in the description and a changelog entry.
- Measure exactly as in the baseline: same machine, game, settings and duration.
- Keep a "Likely" or "Check first" change only if it beats the spread between runs. If it makes no difference, revert it.
- The CI steps in `AGENTS.md` must pass, and anything touching capture, audio, tray or hotkeys needs a check on a Windows machine with a real GPU.
- Log every attempt here, including the reverted ones, so nobody repeats them.

| Date | Change | Before → after | Kept? | Why |
| :--- | :--- | :--- | :--- | :--- |
| 2026-12-30 | Phase 0, telemetry | Not measured | Yes | Needed for the rest |
| 2026-12-30 | 1.1, 1.2, 1.3, 1.4, 4.1 | Not measured | Yes | Bugs, fixed whatever the baseline says |

# YAScreenClipper

<p align="center">
  <strong>Ultra-Lightweight Instant Replay & Game Clipping Engine for Windows, macOS & Linux</strong>
</p>

<p align="center">
  <a href="https://buymeacoffee.com/jaimitus">
    <img src="https://img.shields.io/badge/Buy%20Me%20A%20Coffee-Donate-orange.svg?style=for-the-badge&logo=buy-me-a-coffee" alt="Buy Me A Coffee" />
  </a>
  <img src="https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-blue?style=for-the-badge" alt="Windows | macOS | Linux" />
  <img src="https://img.shields.io/badge/Built%20With-Rust%20%2B%20GPUI-orange?style=for-the-badge&logo=rust" alt="Rust + GPUI" />
  <img src="https://img.shields.io/badge/License-MIT-brightgreen?style=for-the-badge" alt="MIT License" />
</p>

---

## ⚡ Overview

**YAScreenClipper** is a zero-bloat, high-performance Instant Replay and Game Clipping desktop app built in Rust and **GPUI** for **Windows 10/11**, **macOS (Apple Silicon & Intel)**, and **Linux**.

Designed for gamers and creators who demand maximum FPS and instant clipping without background resource hogging, YAScreenClipper continuously records your active display into a rolling memory buffer using hardware encoders. Pressing `Alt + C` instantly flushes your buffer to an MP4 video file with no re-encoding.

> ### 🧱 UI rebuilt on GPUI
> The whole shell moved from **Tauri v2 + React/WebView2** to a **native GPUI**
> desktop app: one Rust view tree, no WebView2 runtime, no Node build step, and
> a single self-contained binary.
>
> A few 1.4.x features are **deferred** in this build while the new shell beds
> in: the REC HUD/overlay, video playback, the trimmer (trim / split / PNG
> snapshot / GIF export), the per-game profile editor, the STATS tab, onboarding
> and the signed auto-updater. Their settings and engine code are retained, and
> [CHANGELOG.md](CHANGELOG.md) lists them explicitly so nothing is discovered as
> a surprise.

---

## ✨ Key Features

- **⚡ Instant Clip Flush:** Snapshot your last 30–120 seconds of gameplay to an MP4 without re-encoding (`Alt + C`).
- **🎯 Hardware Encoding Across Vendors:**
  - **Windows:** DXGI Desktop Duplication + Direct3D 11 (`ID3D11VideoProcessor` with auto-processing/edge-enhancement disabled to avoid driver sharpening) + Media Foundation hardware MFT (**NVIDIA NVENC**, **AMD AMF**, **Intel Quick Sync**) + WASAPI audio loopback & mic (AAC-LC 48 kHz stereo).
  - **macOS (Metal / Apple Silicon & Intel):** Native **ScreenCaptureKit** (`SCStream`, NV12 BT.709, no sharpening) + **VideoToolbox** hardware H.264/HEVC + **AudioConverter** AAC-LC system audio + **AVAssetWriter** pass-through MP4 muxing. GPUI renders natively via Metal. *(Zero external dependencies—uses only Apple system frameworks.)*
  - **Linux:** `ffmpeg` pipeline auto-probing **AMD / Intel VA-API** (`/dev/dri/renderD128`) → **NVIDIA NVENC** → software `libx264`/`libx265` fallback on X11 (`x11grab`).
- **🎮 Per-Game Capture Settings:** Clips are tagged with the foreground game and, optionally, routed into `<clips>/<game>/`, and the last 30 s can be saved automatically when a game exits focus. *(The profile editor UI is deferred; profiles still seed, persist and apply.)*
- **🔇 Game-Focus Friendly:** Saving with `Alt + C` never steals focus from a fullscreen game — you get a native notification and optional sound chime instead.
- **⌨️ Fully Customisable Hotkeys:** Rebind save and arm/disarm from the UI — click, press, done. Persisted in one JSON file. *(Gamepad hotkey bindings via `gilrs` are currently Windows-only.)*
- **🎞️ H.264 or HEVC (H.265):** Pick your codec; HEVC cuts storage in half while staying hardware-accelerated.
- **🛡️ 100% Private & Zero Telemetry:** No user account, no login, no cloud upload, no telemetry sockets, and no background updater service. The only network call is a version check against GitHub Releases when you click `Check for updates`.
- **💧 Ultra-Low Memory Footprint:** Keeps encoded packets in a circular RAM buffer (<100 MB RAM usage for 60 s history at 12 Mbps).
- **🔄 Resilient GPU Recovery (Windows):** Automatically detects resolution switches, UAC prompts, or driver TDR resets (`DXGI_ERROR_DEVICE_RESET`) and re-arms Desktop Duplication seamlessly.

### Default folders

| Platform | Clips folder | Settings & log folder |
| :--- | :--- | :--- |
| **Windows** | `%USERPROFILE%\Videos\YAScreenClipper` | `%APPDATA%\YAScreenClipper\` |
| **macOS** | `~/Movies/YAScreenClipper` | `~/Library/Application Support/YAScreenClipper/` |
| **Linux** | `$XDG_VIDEOS_DIR/YAScreenClipper` (or `~/Videos/YAScreenClipper`) | `$XDG_CONFIG_HOME/yascreenclipper/` (or `~/.config/yascreenclipper/`) |

### Current platform notes

- **macOS:** Grant **Screen Recording** permission in *System Settings → Privacy & Security* on first capture. System audio capture via ScreenCaptureKit works on macOS 13+; microphone capture is not wired yet on macOS.
- **Linux:** Requires `ffmpeg` (and `ffprobe`, `xrandr`, `xdotool` for monitor/foreground detection) at runtime. Wayland screen capture and Linux audio loopback/mic capture are not wired yet.
- **Windows:** Over-sharpening fix explicitly disables `ID3D11VideoProcessor` auto-processing, edge enhancement, and noise reduction. If high-contrast UI text still shows ringing/haloing, switch **Rate Control** to **VBR** or **CQ (80–90)** or raise the bitrate.

---

## ⚔️ Why YAScreenClipper? (Feature Comparison)

| Feature | ⚡ **YAScreenClipper** | NVIDIA ShadowPlay | Medal.tv | Outplayed / Overwolf | SteelSeries GG | OBS Replay Buffer |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Mandatory Account / Login** | ❌ **None (0%)** | ⚠️ Required | ⚠️ Required | ⚠️ Required | ⚠️ Required | ❌ None |
| **RAM Footprint** | ⚡ **< 100 MB** | 🟡 300–600 MB | 🔴 800 MB–1.5 GB | 🔴 1.0–2.0 GB | 🔴 700 MB–1.2 GB | 🟡 400–800 MB |
| **Telemetry / Tracking** | ❌ **Zero** | ⚠️ Yes | ⚠️ Yes | ⚠️ Yes | ⚠️ Yes | ❌ None |
| **Flush Latency (`Alt + C`)** | ⚡ **< 50 ms** | 🟡 ~500 ms | 🔴 2–5 seconds | 🔴 3–10 seconds | 🔴 2–5 seconds | 🟡 ~300 ms |
| **Lossless Stream-Copy Trim** | 🟡 Engine ready, UI deferred | ❌ Separate tool | 🟡 Re-encodes | 🟡 Re-encodes | 🟡 Re-encodes | ❌ None |
| **Single Portable Binary** | ✅ **Yes** | ❌ GeForce Exp. | ❌ Heavy Installer | ❌ Overwolf App | ❌ Huge Suite | ❌ Installer |
| **Background Updater Service** | ❌ **None** | ⚠️ Yes | ⚠️ Yes | ⚠️ Yes | ⚠️ Yes | ❌ None |

---

## 🚀 Quick Start

### 1. Download & Run
Download from the [Releases](https://github.com/rockavoldy/YAScreenClipper/releases) page:
- **Windows:** `YAScreenClipper_<version>_x64-setup.exe` (NSIS), `YAScreenClipper_<version>_x64_en-US.msi` (MSI), or `YAScreenClipper_v<version>_Portable.exe`
- **macOS:** `YAScreenClipper_v<version>_macOS_arm64.tar.gz`
- **Linux:** `YAScreenClipper_v<version>_Linux_x86_64.tar.gz`

### 2. Basic Controls
- `Alt + C`: **Save Instant Replay** (Flushes your active rolling buffer to disk).
- `Alt + Shift + C`: **Arm / Disarm Buffer** (Toggles active recording).
- Both hotkeys are **customisable** — Settings → click the badge → press your combo.
- **Updates:** Settings → About & Updates → `Check for updates` compares your version against the newest release and opens the download page.

If something goes wrong, check `yascreenclipper.log` in the settings folder listed above.

---

## 🛠️ Building from Source

### Prerequisites
- [Rust](https://www.rust-lang.org/tools/install) **1.98+** (the GPUI stack uses `Option::map_or_default`).
- **Windows:** C++ Build Tools for Visual Studio with the Windows 10/11 SDK (`fxc.exe` for HLSL shaders).
- **macOS:** Xcode or Command Line Tools (`clang` compiles `native/macos_bridge.m` against system frameworks).
- **Linux (Debian/Ubuntu):**
  ```bash
  sudo apt-get install -y \
    pkg-config libgtk-3-dev libayatana-appindicator3-dev \
    libxkbcommon-x11-dev libxcb-shape0-dev libxcb-xfixes0-dev \
    libwayland-dev libfontconfig1-dev libasound2-dev libxdo-dev
  # Runtime capture tools:
  sudo apt-get install -y ffmpeg x11-xserver-utils xdotool
  ```

### Build Instructions

```bash
# Clone repository
git clone https://github.com/rockavoldy/YAScreenClipper.git
cd YAScreenClipper

# Build the release binary
cargo build --release

# Windows only: build installers (NSIS + MSI)
cargo install cargo-packager --version 0.11.8 --locked
cargo packager --release
```

`cargo packager` reads `[package.metadata.packager]` in `Cargo.toml`, so the shipped version never drifts from the crate version.

Release profile settings (`opt-level = "s"`, `lto`, `panic = "abort"`, `strip`) keep the binary compact—keep them.

### Windows cross-check from macOS / Linux

`cargo check --target x86_64-pc-windows-msvc` type-checks the real Windows code paths without linking. It needs `llvm-rc` on `PATH` (from Homebrew's `llvm` on macOS) for the GPUI Windows manifest resource.

---

## 📄 License

This project is licensed under the [MIT License](LICENSE).

---

<p align="center">
  Developed with ❤️ by <a href="https://github.com/jaimitus">jaimitus</a>. If you find YAScreenClipper useful, consider <a href="https://buymeacoffee.com/jaimitus">supporting the project</a>!
</p>

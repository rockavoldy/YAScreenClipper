//! Everything the old `commands.rs` did, without IPC.
//!
//! Each `#[tauri::command]` became a plain method on [`AppState`]. Nothing here
//! talks to a UI: these are synchronous, potentially blocking calls, and the
//! view is responsible for running them through
//! `cx.background_spawn(...)` so a flush (which can take a second) never
//! stalls a frame.
//!
//! Kept deliberately close to the original bodies: the clamps, error strings
//! and ordering are user-visible contracts (a rebind that fails must leave the
//! old hotkey live, a settings save must be all-or-nothing, and privacy mode
//! must refuse a flush of desktop footage). Do not "simplify" them.
//!
//! The one structural change is the removal of the event bus. `EVT_CLIP_SAVED`
//! used to drive *both* the gallery insert and the toast in `App.tsx`; with no
//! listener indirection left, [`SaveOutcome`] is returned to the caller, which
//! updates the clip list and raises the toast itself.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use serde::{Deserialize, Serialize};

use crate::clipmeta::{ClipMetaEntry, ClipMetaStore};
use crate::foreground::{foreground_app, foreground_exe, ForegroundApp};
use crate::media::library::{self, ClipMetadata};
use crate::media::recorder::{
    enumerate_monitors, CaptureEngine, ClipWriteResult, Codec, EngineStats, MonitorInfo,
    RateControl, RecorderConfig, RecorderError,
};
use crate::platform::hotkeys::{HotkeyAction, Registered};
use crate::policy::game::{basis, classify, AppKind, Basis};
use crate::settings::{
    CaptureProfile, GameOverride, LoadedSettings, ProfileMapEntry, Settings, SettingsStore,
};

/// How long quitting may wait for the engine and a running save. Quitting runs
/// on the UI thread, so this is also the longest the window can hang.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

/// Shared application state.
///
/// `engine` is `Arc` because a flush must own a handle to run off-thread while
/// the view keeps its own reference. `settings` is an `RwLock` rather than
/// plain state because the 4 Hz stats loop, the foreground watcher and the UI
/// all read it concurrently.
pub struct AppState {
    pub engine: Arc<CaptureEngine>,
    /// Read freely; written only by [`AppState::edit_settings`].
    settings: RwLock<Settings>,
    store: SettingsStore,
    /// Why the saved settings are not in use, if they are not. For the user.
    pub settings_problem: Option<String>,
    /// Whether ECO wants the short buffer right now, as decided by its loop.
    eco_active: AtomicBool,
    /// Favourites + custom tags, persisted to `clip_meta.json` in AppData.
    pub clip_meta: Mutex<ClipMetaStore>,
    /// Guards against two `Alt+C` flushes racing each other. `try_lock` is the
    /// point: if a flush is already running the second press is rejected with
    /// "Save replay already in progress" instead of doubling encoder work.
    pub flush_lock: Arc<parking_lot::Mutex<()>>,
}

impl AppState {
    pub fn new() -> Self {
        Self::open(Settings::config_path(), ClipMetaStore::load())
    }

    /// Loads the settings at `settings_path`. Writes only to add the stock
    /// profiles, so a normal launch leaves the file alone.
    pub fn open(settings_path: PathBuf, clip_meta: ClipMetaStore) -> Self {
        let LoadedSettings {
            store,
            mut settings,
            problem,
        } = SettingsStore::load(settings_path);
        if settings.seed_default_profiles() {
            if let Err(e) = store.save(&settings) {
                log::warn!("[yascreenclipper] could not save the stock profiles: {e}");
            }
        }
        Self {
            engine: Arc::new(CaptureEngine::new()),
            settings: RwLock::new(settings),
            store,
            settings_problem: problem,
            eco_active: AtomicBool::new(false),
            clip_meta: Mutex::new(clip_meta),
            flush_lock: Arc::new(parking_lot::Mutex::new(())),
        }
    }

    /// Whether the settings are what the user saved, rather than stand-ins for
    /// a file that exists but could not be read.
    pub fn settings_are_known(&self) -> bool {
        !self.store.is_blocked()
    }

    pub fn output_dir(&self) -> PathBuf {
        PathBuf::from(self.settings.read().output_dir.clone())
    }

    pub fn settings_snapshot(&self) -> Settings {
        self.settings.read().clone()
    }

    // -----------------------------------------------------------------------
    // Buffer lifecycle
    // -----------------------------------------------------------------------

    /// What the engine should be running right now.
    ///
    /// Arm, restart, settings changes and ECO all go through this, so none of
    /// them can undo another. Pass it to the engine as a closure, never as a
    /// value: the engine calls it once it is that request's turn.
    fn effective_config(&self) -> RecorderConfig {
        crate::policy::eco::effective_config(
            &self.settings.read(),
            self.eco_active.load(Ordering::Acquire),
        )
    }

    fn apply_live_config(&self) {
        self.engine.apply_live(|| self.effective_config());
    }

    /// Sets the privacy gate from the current foreground. Done before the
    /// engine starts: the 2 s poll needs several seconds to notice the desktop,
    /// and everything until then would be recorded.
    fn prime_privacy_gate(&self) {
        let settings = self.settings.read();
        let gate = settings.privacy_pause_when_unfocused
            && classify(foreground_app().as_ref(), &settings.game_overrides).pauses_privacy_mode();
        self.engine.set_privacy_gate(gate);
    }

    /// Initialises DXGI Desktop Duplication + the hardware encoder and starts
    /// filling the in-memory ring buffer.
    ///
    /// Blocking (encoder init takes 100-400 ms). Call via `background_spawn`.
    /// Returns the fresh stats so the caller can flip ARM/SAVE state without
    /// waiting for the next 250 ms telemetry tick.
    pub fn start_replay_buffer(&self) -> Result<EngineStats, String> {
        // Closing the gate clears the ring, so leave an armed engine alone; the
        // start below reports that case.
        if !self.engine.is_running() {
            self.prime_privacy_gate();
        }
        self.engine
            .start(|| self.effective_config())
            .map_err(|e| e.to_string())
    }

    pub fn stop_replay_buffer(&self) -> EngineStats {
        self.engine.stop();
        self.engine.stats()
    }

    /// Re-creates the encoder from the current settings.
    ///
    /// fps, bitrate, codec, rate control, GOP, monitor and audio source are
    /// baked into the MFT when the engine starts, so a settings edit can only
    /// take effect by rebuilding it. The engine serialises back-to-back
    /// requests (typing a bitrate fires one patch per accepted value) and reads
    /// the settings when each one's turn comes, so the last always ends with an
    /// encoder built from the newest settings. Does nothing once disarmed.
    ///
    /// Blocking (encoder init takes 100-400 ms). Call via `background_spawn`.
    pub fn restart_replay_buffer(&self) -> Result<EngineStats, String> {
        self.prime_privacy_gate();
        self.engine
            .restart(|| self.effective_config())
            .map_err(|e| e.to_string())
    }

    pub fn engine_stats(&self) -> EngineStats {
        self.engine.stats()
    }

    pub fn is_armed(&self) -> bool {
        self.engine.is_running()
    }

    /// ECO switched on or off. Changes the live buffer length, never the saved
    /// setting.
    pub fn set_eco_active(&self, active: bool) {
        self.eco_active.store(active, Ordering::Release);
        self.apply_live_config();
    }

    pub fn set_privacy_gate(&self, gate: bool) {
        self.engine.set_privacy_gate(gate);
    }

    pub fn is_privacy_gated(&self) -> bool {
        self.engine.is_privacy_gated()
    }

    // -----------------------------------------------------------------------
    // Save path
    // -----------------------------------------------------------------------

    /// Flushes the ring buffer to a finalised `.mp4`.
    ///
    /// Blocking (this is the expensive one — hundreds of ms for 60 s of 1440p)
    /// and must run on `background_spawn`.
    ///
    /// `max_seconds` lets the tray ask for "last 30 s" out of a 120 s buffer
    /// without reconfiguring the engine. `game_override` is used by the
    /// auto-save-on-game-exit flow: the game that just lost focus is tagged
    /// even though it is no longer the foreground process at flush time.
    ///
    /// Privacy mode never saves anything but gameplay. The ring is usually empty
    /// then anyway, so this fails with an actionable message instead of a bare
    /// "empty buffer".
    pub fn save_instant_replay(
        &self,
        max_seconds: Option<f32>,
        trigger: SaveTrigger,
        game_override: Option<String>,
    ) -> Result<SaveOutcome, SaveError> {
        let folder = {
            let settings = self.settings.read();
            match game_override {
                Some(exe) => folder_for(&settings, &exe, AppKind::Game),
                None => save_folder(&settings, foreground_app().as_ref()).map_err(SaveError::Privacy)?,
            }
        };

        // The guard is real, not decoration: two Alt+C presses must not race
        // the encoder.
        let _guard = self.flush_lock.try_lock().ok_or(SaveError::InProgress)?;

        // Per-game organisation: route the flush into output_dir/<game>/. The
        // subfolder is recomputed on every save so it can never go stale.
        self.engine.set_output_subfolder(folder.clone());

        let result: ClipWriteResult = self.engine.flush_to_disk(max_seconds)?;

        let path = PathBuf::from(&result.path);
        let thumbnail = library::extract_thumbnail(
            &path,
            (result.duration_seconds * 0.35).clamp(0.2, 6.0),
        )
        .ok();

        let now = chrono::Utc::now().timestamp_millis();
        let clip = ClipMetadata {
            id: format!("{}-{now}", result.file_name),
            path: result.path.clone(),
            file_name: result.file_name.clone(),
            title: result.file_name.trim_end_matches(".mp4").replace('_', " "),
            duration_seconds: result.duration_seconds,
            size_bytes: result.size_bytes,
            created_unix_ms: now,
            width: result.width,
            height: result.height,
            fps: result.fps,
            has_audio: result.has_audio,
            game: folder,
            thumbnail,
            favorite: false,
            tags: Vec::new(),
        };

        log::info!(
            "[yascreenclipper] saved {} ({:.1}s, {:.1} MB) in {:.1} ms",
            clip.file_name,
            clip.duration_seconds,
            clip.size_bytes as f32 / 1_048_576.0,
            result.flush_ms
        );

        Ok(SaveOutcome {
            clip,
            flush_ms: result.flush_ms,
            trigger,
        })
    }

    // -----------------------------------------------------------------------
    // Library
    // -----------------------------------------------------------------------

    /// Scans the output folder, folding in favourites + tags from the sidecar.
    /// Blocking: probes uncached files through Media Foundation.
    pub fn recorded_clips(&self, with_thumbnails: bool) -> Result<Vec<ClipMetadata>, String> {
        let dir = self.output_dir();
        let mut clips = library::scan_directory(&dir, with_thumbnails)
            .map_err(|e| e.to_string())?;
        self.clip_meta.lock().merge_into(&mut clips);
        Ok(clips)
    }

    pub fn delete_clip(&self, path: &str) -> Result<(), String> {
        library::delete_clip(Path::new(path)).map_err(|e| e.to_string())
    }

    /// Deletes several clips at once. Returns how many were actually removed.
    pub fn delete_clips(&self, paths: &[String]) -> u32 {
        let mut deleted = 0u32;
        for p in paths {
            if library::delete_clip(Path::new(p)).is_ok() {
                deleted += 1;
            }
        }
        deleted
    }

    /// Removes every recorded clip from the output folder. Blocking.
    pub fn delete_all_clips(&self) -> Result<u32, String> {
        let dir = self.output_dir();
        let clips = library::scan_directory(&dir, false).map_err(|e| e.to_string())?;
        let mut deleted = 0u32;
        for c in &clips {
            if library::delete_clip(Path::new(&c.path)).is_ok() {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Deletes clips older than `days`. Blocking.
    ///
    /// The output folder can hold the user's own videos, so only files the app
    /// named itself qualify, and favourites never do.
    pub fn cleanup_old_clips(&self, days: u32) -> Result<u32, String> {
        let cutoff = chrono::Utc::now() - chrono::Duration::days(days.max(1) as i64);
        self.delete_clips_before(cutoff.timestamp_millis())
    }

    fn delete_clips_before(&self, cutoff_unix_ms: i64) -> Result<u32, String> {
        // Unknown favourites mean nothing is safe to delete.
        let favorites = self.clip_meta.lock().favorite_file_names()?;
        let dir = self.output_dir();
        if !dir.exists() {
            return Ok(0);
        }
        let old = library::generated_clips_before(&dir, cutoff_unix_ms)
            .map_err(|e| e.to_string())?;
        let mut deleted = 0u32;
        for path in old {
            let is_favorite = path
                .file_name()
                .is_some_and(|name| favorites.contains(&name.to_string_lossy().to_lowercase()));
            if !is_favorite && library::delete_clip(&path).is_ok() {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    pub fn rename_clip(&self, path: &str, new_name: &str) -> Result<String, String> {
        let src = PathBuf::from(path);
        let sanitized: String = new_name
            .chars()
            .filter(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            .collect();
        let name = if sanitized.to_ascii_lowercase().ends_with(".mp4") {
            sanitized
        } else {
            format!("{sanitized}.mp4")
        };
        let dest = src
            .parent()
            .ok_or_else(|| "clip has no parent directory".to_string())?
            .join(name);
        std::fs::rename(&src, &dest).map_err(|e| e.to_string())?;
        // Keep favourites/tags attached across the rename: the sidecar is keyed
        // by path, so the entry moves to the new path.
        self.clip_meta
            .lock()
            .migrate(&src.to_string_lossy(), &dest.to_string_lossy());
        Ok(dest.to_string_lossy().to_string())
    }

    // -----------------------------------------------------------------------
    // Clip metadata (favourites + tags)
    // -----------------------------------------------------------------------

    pub fn set_clip_favorite(&self, path: &str, favorite: bool) -> Result<ClipMetaEntry, String> {
        if !Path::new(path).exists() {
            return Err(format!("clip not found: {path}"));
        }
        self.clip_meta.lock().set_favorite(path, favorite)
    }

    pub fn set_clip_tags(&self, path: &str, tags: Vec<String>) -> Result<ClipMetaEntry, String> {
        if !Path::new(path).exists() {
            return Err(format!("clip not found: {path}"));
        }
        self.clip_meta.lock().set_tags(path, tags)
    }

    pub fn set_clips_favorite(&self, paths: &[String], favorite: bool) -> u32 {
        self.clip_meta.lock().set_favorite_many(paths, favorite)
    }

    pub fn add_clips_tag(&self, paths: &[String], tag: &str) -> u32 {
        self.clip_meta.lock().add_tag_many(paths, tag)
    }

    pub fn remove_clips_tag(&self, paths: &[String], tag: &str) -> u32 {
        self.clip_meta.lock().remove_tag_many(paths, tag)
    }

    // -----------------------------------------------------------------------
    // Settings
    // -----------------------------------------------------------------------

    pub fn get_settings(&self) -> Settings {
        self.settings.read().clone()
    }

    /// The one way settings change: edit a copy, save it, then swap it in. If
    /// `edit` or the save fails, the live settings and the file stay as they
    /// were.
    ///
    /// Edits are serialised, and readers are only blocked for the swap. `edit`
    /// must not touch the engine, which reads the settings itself.
    fn edit_settings(
        &self,
        edit: impl FnOnce(&mut Settings) -> Result<(), String>,
    ) -> Result<Settings, String> {
        let current = self.settings.upgradable_read();
        let mut next = current.clone();
        edit(&mut next)?;
        self.store.save(&next)?;
        *RwLockUpgradableReadGuard::upgrade(current) = next.clone();
        Ok(next)
    }

    /// Applies a patch, all-or-nothing.
    ///
    /// A combo owned by another app, an output folder that cannot be created, a
    /// locked registry or a failed save each reject the whole patch: hotkeys and
    /// launch-at-startup go back to what they were, and nothing is persisted.
    /// The engine only hears about settings that were saved.
    ///
    /// Must run on the thread that owns the hotkey manager. `set_autostart`
    /// writes the registry, which is why tests inject it.
    pub fn update_settings(
        &self,
        patch: SettingsPatch,
        hotkeys: &mut Registered,
        set_autostart: &mut dyn FnMut(bool) -> Result<(), String>,
    ) -> Result<Settings, String> {
        let mut rebound = Vec::new();
        let mut previous_autostart = None;

        let saved = self.edit_settings(|s| {
            // Conflicts are rejected up front so one combo can never drive both
            // actions.
            hotkey_conflict(&patch, s)?;
            let launched_at_startup = s.launch_at_startup;
            apply_patch_values(&patch, s)?;

            for (action, combo) in [
                (HotkeyAction::Save, &patch.hotkey_save),
                (HotkeyAction::Toggle, &patch.hotkey_toggle),
            ] {
                if let Some(combo) = combo {
                    rebound.push((action, hotkeys.rebind(action, combo)?));
                }
            }
            if let Some(on) = patch.launch_at_startup {
                set_autostart(on)?;
                previous_autostart = Some(launched_at_startup);
            }
            Ok(())
        });

        let settings = match saved {
            Ok(settings) => settings,
            Err(e) => {
                for (action, previous) in rebound.into_iter().rev() {
                    hotkeys.restore(action, previous);
                }
                if let Some(Err(undo)) = previous_autostart.map(set_autostart) {
                    log::warn!("[yascreenclipper] could not undo launch at startup: {undo}");
                }
                return Err(e);
            }
        };

        self.apply_live_config();
        if patch.privacy_pause_when_unfocused.is_some() {
            // Follow the switch now instead of at the next 2 s poll.
            self.prime_privacy_gate();
        }
        Ok(settings)
    }

    // -----------------------------------------------------------------------
    // Profiles (persisted; the editor UI is deferred but apply/seed stay live)
    // -----------------------------------------------------------------------

    pub fn get_profiles(&self) -> Vec<CaptureProfile> {
        self.settings.read().profiles.clone()
    }

    pub fn save_profile(&self, profile: CaptureProfile) -> Result<Settings, String> {
        let id = profile.id.trim().to_ascii_lowercase();
        if id.is_empty() {
            return Err("profile id cannot be empty".into());
        }
        let mut profile = profile;
        profile.id = id.clone();
        if profile.name.trim().is_empty() {
            profile.name = id.clone();
        } else {
            profile.name = profile.name.trim().to_string();
        }
        profile.buffer_seconds = profile.buffer_seconds.clamp(5, 600);
        profile.target_fps = profile.target_fps.clamp(24, 240);
        profile.bitrate_kbps = profile.bitrate_kbps.clamp(1_000, 150_000);

        self.edit_settings(|s| {
            if let Some(existing) = s.profiles.iter_mut().find(|p| p.id == id) {
                *existing = profile;
            } else {
                s.profiles.push(profile);
            }
            Ok(())
        })
    }

    pub fn delete_profile(&self, profile_id: &str) -> Result<Settings, String> {
        self.edit_settings(|s| {
            let before = s.profiles.len();
            s.profiles.retain(|p| p.id != profile_id);
            if s.profiles.len() == before {
                return Err(format!("profile '{profile_id}' not found"));
            }
            s.profile_map.retain(|m| m.profile_id != profile_id);
            Ok(())
        })
    }

    /// Replaces the whole exe → profile map. Rows with empty exes or unknown
    /// profile ids are dropped; duplicate exes keep the first entry.
    pub fn set_profile_map(&self, map: Vec<ProfileMapEntry>) -> Result<Settings, String> {
        self.edit_settings(|s| {
            let mut seen = std::collections::HashSet::new();
            let cleaned: Vec<ProfileMapEntry> = map
                .into_iter()
                .filter_map(|m| {
                    let exe = m.exe_name.trim().to_ascii_lowercase();
                    if exe.is_empty() || s.profile_by_id(&m.profile_id).is_none() {
                        return None;
                    }
                    if !seen.insert(exe.clone()) {
                        return None;
                    }
                    Some(ProfileMapEntry {
                        profile_id: m.profile_id,
                        exe_name: exe,
                    })
                })
                .collect();
            s.profile_map = cleaned;
            Ok(())
        })
    }

    /// Applies a profile right now: the buffer window changes live on the
    /// running engine, while fps/bitrate/codec are persisted and take effect on
    /// the next engine start (the settings panel restarts it automatically).
    pub fn apply_profile(&self, profile_id: &str) -> Result<Settings, String> {
        let settings = self.edit_settings(|s| {
            let profile = s
                .profile_by_id(profile_id)
                .cloned()
                .ok_or_else(|| format!("profile '{profile_id}' not found"))?;
            s.apply_profile_values(&profile);
            Ok(())
        })?;
        self.apply_live_config();
        Ok(settings)
    }

    // -----------------------------------------------------------------------
    // System
    // -----------------------------------------------------------------------

    pub fn system_report(&self) -> SystemReport {
        SystemReport {
            os: std::env::consts::OS.to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            process_rss_bytes: crate::media::recorder::process_rss_bytes(),
            output_dir: self.settings.read().output_dir.clone(),
            monitors: enumerate_monitors(),
        }
    }

    /// Stops the engine and lets a running save finish, because exiting in the
    /// middle of one leaves a broken file. Gives up after [`SHUTDOWN_LIMIT`].
    pub fn quit(&self) {
        let deadline = Instant::now() + SHUTDOWN_LIMIT;
        self.engine.shutdown(deadline);
        if self.flush_lock.try_lock_until(deadline).is_none() {
            log::warn!("[yascreenclipper] quitting while a save is still running");
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Save result
// ---------------------------------------------------------------------------

/// Who asked for the save. Replaces the `triggered_by` string + `open_trimmer`
/// bool pair from the event payload.
///
/// `OpenTrimmer` was decided in Rust because the hotkey path must never raise
/// the deck mid-game. With the trimmer deferred there is nothing to open, so
/// that field is gone on purpose rather than half-ported: the view always
/// reports the result on the status line (plus a native notification), and
/// raises the window only when [`safe_to_raise`] allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveTrigger {
    Ui,
    Hotkey,
    Tray,
    Autosave,
}

impl SaveTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            SaveTrigger::Ui => "ui",
            SaveTrigger::Hotkey => "hotkey",
            SaveTrigger::Tray => "tray",
            SaveTrigger::Autosave => "autosave",
        }
    }
}

/// Why a save produced no clip. The text is for the user.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("Save replay already in progress")]
    InProgress,
    /// Privacy mode refused, because the clip would show something other than a
    /// game. Holds what the user can do about it.
    #[error("{0}")]
    Privacy(String),
    #[error(transparent)]
    Engine(#[from] RecorderError),
}

/// A finished save, returned to the caller instead of emitted as an event.
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub clip: ClipMetadata,
    pub flush_ms: f32,
    pub trigger: SaveTrigger,
}

// ---------------------------------------------------------------------------
// Settings patch
// ---------------------------------------------------------------------------

/// Wire-compatible with the old IPC struct: `camelCase` keys, every field
/// optional, so a patch from any source only touches what it names.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    pub buffer_seconds: Option<u32>,
    pub target_fps: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    pub codec: Option<Codec>,
    pub rate_control: Option<RateControl>,
    pub gop_seconds: Option<u32>,
    pub quality_level: Option<u32>,
    pub monitor_index: Option<u32>,
    pub capture_system_audio: Option<bool>,
    pub capture_microphone: Option<bool>,
    pub output_dir: Option<String>,
    pub open_trimmer_after_save: Option<bool>,
    pub minimize_to_tray: Option<bool>,
    pub autostart_buffer: Option<bool>,
    pub play_save_sound: Option<bool>,
    pub hotkey_save: Option<String>,
    pub hotkey_toggle: Option<String>,
    pub always_on_top: Option<bool>,
    pub auto_switch_profiles: Option<bool>,
    pub launch_at_startup: Option<bool>,
    pub auto_cleanup_days: Option<u32>,
    pub organize_by_game: Option<bool>,
    pub autosave_on_game_exit: Option<bool>,
    pub hud_enabled: Option<bool>,
    pub privacy_pause_when_unfocused: Option<bool>,
    pub game_volume: Option<u32>,
    pub mic_volume: Option<u32>,
    pub adaptive_eco: Option<bool>,
    pub eco_battery_threshold_pct: Option<u32>,
    pub eco_ram_free_gbs: Option<u32>,
    /// Replaces the whole list.
    pub game_overrides: Option<Vec<GameOverride>>,
}

impl SettingsPatch {
    /// Fields that are baked into the capture/encode pipeline when
    /// [`CaptureEngine::start`] runs. A patch touching any of them only takes
    /// effect after the engine is restarted; the deck does that automatically
    /// while armed.
    ///
    /// Everything else (buffer window, volumes, topmost, privacy, output
    /// folder) applies live, see [`AppState::update_settings`].
    pub fn affects_encoder(&self) -> bool {
        self.target_fps.is_some()
            || self.bitrate_kbps.is_some()
            || self.codec.is_some()
            || self.rate_control.is_some()
            || self.gop_seconds.is_some()
            || self.quality_level.is_some()
            || self.monitor_index.is_some()
            || self.capture_system_audio.is_some()
            || self.capture_microphone.is_some()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemReport {
    pub os: String,
    pub app_version: String,
    pub process_rss_bytes: u64,
    pub output_dir: String,
    pub monitors: Vec<MonitorInfo>,
}

// ---------------------------------------------------------------------------
// Settings patch application
// ---------------------------------------------------------------------------

/// Rejects a patch whose hotkeys would collide. Pure so the messages — which
/// are user-facing — can be asserted without an engine or a registry.
pub fn hotkey_conflict(patch: &SettingsPatch, current: &Settings) -> Result<(), String> {
    use crate::platform::hotkeys::normalize_binding as norm;

    if let (Some(a), Some(b)) = (patch.hotkey_save.as_ref(), patch.hotkey_toggle.as_ref()) {
        if norm(a) == norm(b) {
            return Err(format!(
                "save and arm/disarm hotkeys cannot share the same combo '{a}'"
            ));
        }
    }
    if let Some(v) = patch.hotkey_save.as_ref() {
        if norm(v) == norm(&current.hotkey_toggle) {
            return Err(format!("'{v}' is already used by the arm/disarm hotkey"));
        }
    }
    if let Some(v) = patch.hotkey_toggle.as_ref() {
        if norm(v) == norm(&current.hotkey_save) {
            return Err(format!("'{v}' is already used by the save hotkey"));
        }
    }
    Ok(())
}

/// Applies every field of `patch` to `settings` with the original clamps. Side
/// effects are [`AppState::update_settings`]' job.
///
/// The one failure mode is the output folder: it is created here before the
/// path is stored, so a patch that changes it fails instead of persisting a
/// folder the engine cannot write to.
pub fn apply_patch_values(patch: &SettingsPatch, settings: &mut Settings) -> Result<(), String> {
    if let Some(v) = patch.buffer_seconds {
        settings.buffer_seconds = v.clamp(5, 600);
    }
    if let Some(v) = patch.target_fps {
        settings.target_fps = v.clamp(24, 240);
    }
    if let Some(v) = patch.bitrate_kbps {
        // Matches the settings panel's numeric field (`BITRATE_MIN..=MAX` in
        // `ui::settings`); the engine itself accepts a wider range, but the UI
        // never offers it.
        settings.bitrate_kbps = v.clamp(3_000, 30_000);
    }
    if let Some(v) = patch.codec {
        settings.codec = v;
    }
    if let Some(v) = patch.rate_control {
        settings.rate_control = v;
    }
    if let Some(v) = patch.gop_seconds {
        settings.gop_seconds = v.clamp(1, 10);
    }
    if let Some(v) = patch.quality_level {
        settings.quality_level = v.clamp(1, 100);
    }
    if let Some(v) = patch.monitor_index {
        settings.monitor_index = v;
    }
    if let Some(v) = patch.capture_system_audio {
        settings.capture_system_audio = v;
    }
    if let Some(v) = patch.capture_microphone {
        settings.capture_microphone = v;
    }
    if let Some(v) = patch.output_dir.as_ref() {
        std::fs::create_dir_all(v).map_err(|e| e.to_string())?;
        settings.output_dir = v.clone();
    }
    if let Some(v) = patch.hotkey_save.as_ref() {
        settings.hotkey_save = v.clone();
    }
    if let Some(v) = patch.hotkey_toggle.as_ref() {
        settings.hotkey_toggle = v.clone();
    }
    if let Some(v) = patch.open_trimmer_after_save {
        settings.open_trimmer_after_save = v;
    }
    if let Some(v) = patch.minimize_to_tray {
        settings.minimize_to_tray = v;
    }
    if let Some(v) = patch.autostart_buffer {
        settings.autostart_buffer = v;
    }
    if let Some(v) = patch.play_save_sound {
        settings.play_save_sound = v;
    }
    if let Some(v) = patch.always_on_top {
        settings.always_on_top = v;
    }
    if let Some(v) = patch.auto_switch_profiles {
        settings.auto_switch_profiles = v;
    }
    if let Some(v) = patch.launch_at_startup {
        settings.launch_at_startup = v;
    }
    if let Some(v) = patch.auto_cleanup_days {
        settings.auto_cleanup_days = v;
    }
    if let Some(v) = patch.organize_by_game {
        settings.organize_by_game = v;
    }
    if let Some(v) = patch.autosave_on_game_exit {
        settings.autosave_on_game_exit = v;
    }
    if let Some(v) = patch.hud_enabled {
        // No HUD in phase 1. The field is persisted so a later build picks it
        // up unchanged; nothing else happens.
        settings.hud_enabled = v;
    }
    if let Some(v) = patch.privacy_pause_when_unfocused {
        settings.privacy_pause_when_unfocused = v;
    }
    if let Some(v) = patch.game_volume {
        settings.game_volume = v.clamp(0, 100);
    }
    if let Some(v) = patch.mic_volume {
        settings.mic_volume = v.clamp(0, 100);
    }
    if let Some(v) = patch.adaptive_eco {
        settings.adaptive_eco = v;
    }
    if let Some(v) = patch.eco_battery_threshold_pct {
        settings.eco_battery_threshold_pct = v.clamp(5, 100);
    }
    if let Some(v) = patch.eco_ram_free_gbs {
        settings.eco_ram_free_gbs = v.clamp(1, 32);
    }
    if let Some(v) = patch.game_overrides.as_ref() {
        settings.game_overrides = v.clone();
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Policy helpers (ported verbatim, including the comments' intent)
// ---------------------------------------------------------------------------

/// Sanitises an executable name into a safe folder name.
pub fn game_folder_name(exe: &str) -> Option<String> {
    let exe = exe.to_ascii_lowercase();
    let stem = match exe.rfind('.') {
        Some(i) if i > 0 => &exe[..i],
        _ => exe.as_str(),
    };
    let sanitized: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = sanitized.trim_matches('-').to_string();
    if name.is_empty() { None } else { Some(name) }
}

/// Where a clip saved while `app` has focus goes: a per-game folder, or `None`
/// for the output root. `Err` is the message to show when privacy mode refuses
/// the save, because it would hold something other than gameplay.
pub fn save_folder(
    settings: &Settings,
    app: Option<&ForegroundApp>,
) -> Result<Option<String>, String> {
    let basis = basis(app, &settings.game_overrides);
    let kind = basis.kind();
    if settings.privacy_pause_when_unfocused && kind.pauses_privacy_mode() {
        let next = match app {
            Some(app) if basis != Basis::Shell => {
                format!("If {} is one, mark it as a game in Settings.", app.exe)
            }
            _ => "Focus a game to record again.".to_string(),
        };
        return Err(format!(
            "Privacy mode: nothing recorded — no game is focused. {next}"
        ));
    }
    Ok(app.and_then(|app| folder_for(settings, &app.exe, kind)))
}

fn folder_for(settings: &Settings, exe: &str, kind: AppKind) -> Option<String> {
    (settings.organize_by_game && kind.is_game())
        .then(|| game_folder_name(exe))
        .flatten()
}

/// Whether raising the deck is safe. Raising the window mid-match
/// minimises/pauses exclusive-fullscreen games, so this is only true when the
/// foreground is *explicitly* our own window or the desktop; an undetectable
/// foreground (`None`) is treated as unsafe.
///
/// This is the one deliberate behaviour change from the Tauri build: there the
/// toast fired only when `open_trimmer && !safe_to_raise`, i.e. a toast was
/// mutually exclusive with raising. Now that the native notification plus the
/// in-app status line are the confirmation and the trimmer is gone, the save
/// path *always* notifies and *additionally* raises when safe. Commented here
/// so it does not read as a bug.
pub fn safe_to_raise() -> bool {
    safe_to_raise_for(foreground_exe().as_deref())
}

/// Pure helper so the rule can be unit-tested without a live foreground.
pub fn safe_to_raise_for(focused_exe: Option<&str>) -> bool {
    focused_exe.is_some_and(crate::policy::game::is_shell)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::platform::hotkeys::recorder::Recorder;
    use crate::policy::eco::ECO_BUFFER_SECONDS;

    fn defaults() -> Settings {
        Settings::default()
    }

    /// A state whose files all live in a fresh temp folder, never in the user's
    /// config. Returns the folder too; clips go to its `clips` subfolder.
    pub(crate) fn temp_state(tag: &str) -> (AppState, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "yascreenclipper-state-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("clips")).unwrap();
        let settings = Settings {
            output_dir: dir.join("clips").to_string_lossy().to_string(),
            ..defaults()
        };
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        (open_in(&dir), dir)
    }

    fn open_in(dir: &Path) -> AppState {
        AppState::open(
            dir.join("settings.json"),
            ClipMetaStore::load_from(dir.join("clip_meta.json")),
        )
    }

    /// Makes every later settings save fail.
    pub(crate) fn break_saving(dir: &Path) {
        std::fs::create_dir(dir.join("settings.json.tmp")).unwrap();
    }

    pub(crate) fn hotkeys(os: &Recorder) -> Registered {
        let (hotkeys, problem) =
            Registered::install_with(Some(Box::new(os.clone())), "Alt+C", "Alt+Shift+C");
        assert_eq!(problem, None);
        hotkeys
    }

    fn update(state: &AppState, patch: SettingsPatch) -> Result<Settings, String> {
        state.update_settings(patch, &mut hotkeys(&Recorder::default()), &mut |_| Ok(()))
    }

    #[test]
    fn save_trigger_strings_match_the_old_payload() {
        // The event payload used exactly these four values; log lines and
        // notifications still key off them.
        assert_eq!(SaveTrigger::Ui.as_str(), "ui");
        assert_eq!(SaveTrigger::Hotkey.as_str(), "hotkey");
        assert_eq!(SaveTrigger::Tray.as_str(), "tray");
        assert_eq!(SaveTrigger::Autosave.as_str(), "autosave");
    }

    #[test]
    fn game_folder_name_strips_extensions_and_sanitizes() {
        assert_eq!(game_folder_name("cs2.exe").as_deref(), Some("cs2"));
        assert_eq!(game_folder_name("Elden Ring.exe").as_deref(), Some("elden-ring"));
        // A name made only of separators sanitises to nothing.
        assert_eq!(game_folder_name("   .exe"), None);
    }

    /// (what, app, folder, refused in privacy mode)
    fn focused_apps() -> [(&'static str, Option<ForegroundApp>, Option<&'static str>, bool); 6] {
        let app = |exe: &str, fills_monitor| {
            Some(ForegroundApp {
                exe: exe.into(),
                fills_monitor,
            })
        };
        [
            ("borderless game", app("cs2.exe", Some(true)), Some("cs2"), false),
            ("elevated game", app("valorant.exe", Some(true)), Some("valorant"), false),
            ("browser", app("chrome.exe", Some(true)), None, true),
            ("our own window", app("yascreenclipper.exe", Some(false)), None, true),
            ("window size unknown", app("cs2.exe", None), None, false),
            ("failed query", None, None, false),
        ]
    }

    #[test]
    fn only_games_get_their_own_folder() {
        for (what, app, folder, _) in focused_apps() {
            assert_eq!(
                save_folder(&defaults(), app.as_ref()),
                Ok(folder.map(String::from)),
                "{what}"
            );
            let flat = Settings {
                organize_by_game: false,
                ..defaults()
            };
            assert_eq!(save_folder(&flat, app.as_ref()), Ok(None), "{what}");
        }
    }

    #[test]
    fn privacy_mode_refuses_to_save_anything_known_not_to_be_a_game() {
        let mut settings = Settings {
            privacy_pause_when_unfocused: true,
            ..defaults()
        };
        for (what, app, _, refused) in focused_apps() {
            assert_eq!(save_folder(&settings, app.as_ref()).is_err(), refused, "{what}");
        }

        // The message says what to do about a wrong guess, and doing it works.
        let app = ForegroundApp {
            exe: "mygame.exe".into(),
            fills_monitor: Some(false),
        };
        let message = save_folder(&settings, Some(&app)).unwrap_err();
        assert!(message.contains("mygame.exe"), "{message}");
        settings.game_overrides.push(GameOverride {
            exe_name: "mygame.exe".into(),
            is_game: true,
        });
        assert_eq!(save_folder(&settings, Some(&app)), Ok(Some("mygame".into())));
    }

    #[test]
    fn safe_to_raise_only_for_our_own_windows() {
        assert!(safe_to_raise_for(Some("yascreenclipper.exe")));
        assert!(safe_to_raise_for(Some("explorer.exe")));
        assert!(safe_to_raise_for(Some("YASCREENCLIPPER.EXE")));
        // A game, an unknown process, and an undetectable foreground are all
        // "do not steal focus".
        assert!(!safe_to_raise_for(Some("cs2.exe")));
        assert!(!safe_to_raise_for(None));
    }

    #[test]
    fn settings_patch_uses_camel_case_keys() {
        // The GPUI view builds patches in Rust, but keeping the wire shape
        // means a JSON patch from any source (tests, a future CLI) still works.
        let patch: SettingsPatch =
            serde_json::from_str(r#"{"bufferSeconds":30,"targetFps":120}"#).unwrap();
        assert_eq!(patch.buffer_seconds, Some(30));
        assert_eq!(patch.target_fps, Some(120));
        assert!(patch.codec.is_none());
    }

    #[test]
    fn rejects_the_same_combo_for_both_hotkeys() {
        let current = defaults();
        let patch = SettingsPatch {
            hotkey_save: Some("Alt+C".into()),
            hotkey_toggle: Some("Alt+C".into()),
            ..Default::default()
        };
        let err = hotkey_conflict(&patch, &current).unwrap_err();
        assert!(err.contains("cannot share the same combo"), "{err}");
    }

    #[test]
    fn rejects_the_same_gamepad_button_for_both_hotkeys() {
        let current = defaults();
        let patch = SettingsPatch {
            hotkey_save: Some("Pad+0".into()),
            hotkey_toggle: Some("pad+button 0".into()),
            ..Default::default()
        };
        let err = hotkey_conflict(&patch, &current).unwrap_err();
        assert!(err.contains("cannot share the same combo"), "{err}");
    }

    #[test]
    fn rejects_a_combo_owned_by_the_other_action() {
        let current = defaults(); // Alt+C save, Alt+Shift+C toggle
        let patch = SettingsPatch {
            hotkey_save: Some("Alt+Shift+C".into()),
            ..Default::default()
        };
        let err = hotkey_conflict(&patch, &current).unwrap_err();
        assert!(err.contains("already used by the arm/disarm hotkey"), "{err}");

        let patch = SettingsPatch {
            hotkey_toggle: Some("Alt+C".into()),
            ..Default::default()
        };
        let err = hotkey_conflict(&patch, &current).unwrap_err();
        assert!(err.contains("already used by the save hotkey"), "{err}");
    }

    #[test]
    fn a_patch_naming_only_one_hotkey_does_not_conflict_with_itself() {
        let current = defaults();
        let patch = SettingsPatch {
            hotkey_save: Some("Ctrl+Alt+Z".into()),
            ..Default::default()
        };
        assert!(hotkey_conflict(&patch, &current).is_ok());
    }

    #[test]
    fn clamps_are_applied_to_every_numeric_field() {
        let mut s = defaults();
        let patch = SettingsPatch {
            buffer_seconds: Some(1),
            target_fps: Some(999),
            bitrate_kbps: Some(1),
            rate_control: Some(RateControl::Quality),
            gop_seconds: Some(99),
            quality_level: Some(0),
            game_volume: Some(500),
            mic_volume: Some(500),
            eco_battery_threshold_pct: Some(0),
            eco_ram_free_gbs: Some(99),
            ..Default::default()
        };
        apply_patch_values(&patch, &mut s).unwrap();

        assert_eq!(s.buffer_seconds, 5);
        assert_eq!(s.target_fps, 240);
        assert_eq!(s.bitrate_kbps, 3_000);
        assert_eq!(s.rate_control, RateControl::Quality);
        assert_eq!(s.gop_seconds, 10);
        assert_eq!(s.quality_level, 1);
        assert_eq!(s.game_volume, 100);
        assert_eq!(s.mic_volume, 100);
        assert_eq!(s.eco_battery_threshold_pct, 5);
        assert_eq!(s.eco_ram_free_gbs, 32);
    }

    #[test]
    fn only_engine_baked_fields_require_a_restart() {
        // Every field the MFT/capture stack reads at `CaptureEngine::start`.
        for patch in [
            SettingsPatch {
                target_fps: Some(120),
                ..Default::default()
            },
            SettingsPatch {
                bitrate_kbps: Some(20_000),
                ..Default::default()
            },
            SettingsPatch {
                codec: Some(Codec::Hevc),
                ..Default::default()
            },
            SettingsPatch {
                rate_control: Some(RateControl::Vbr),
                ..Default::default()
            },
            SettingsPatch {
                gop_seconds: Some(2),
                ..Default::default()
            },
            SettingsPatch {
                quality_level: Some(90),
                ..Default::default()
            },
            SettingsPatch {
                monitor_index: Some(1),
                ..Default::default()
            },
            SettingsPatch {
                capture_system_audio: Some(false),
                ..Default::default()
            },
            SettingsPatch {
                capture_microphone: Some(true),
                ..Default::default()
            },
        ] {
            assert!(
                patch.affects_encoder(),
                "{patch:?} must restart the encoder"
            );
        }

        // These all apply live.
        let live = SettingsPatch {
            buffer_seconds: Some(30),
            game_volume: Some(50),
            mic_volume: Some(50),
            always_on_top: Some(true),
            privacy_pause_when_unfocused: Some(true),
            output_dir: Some("C:\\clips".into()),
            ..Default::default()
        };
        assert!(!live.affects_encoder());
    }

    #[test]
    fn a_patch_only_touches_the_fields_it_names() {
        let mut s = defaults();
        let patch = SettingsPatch {
            codec: Some(Codec::Hevc),
            ..Default::default()
        };
        apply_patch_values(&patch, &mut s).unwrap();
        assert_eq!(
            s,
            Settings {
                codec: Codec::Hevc,
                ..defaults()
            }
        );
    }

    #[test]
    fn hud_fields_are_persisted_but_inert() {
        // The HUD is deferred; toggling it must still round-trip through
        // settings.json so a later build can honour it.
        let mut s = defaults();
        let patch = SettingsPatch {
            hud_enabled: Some(true),
            ..Default::default()
        };
        apply_patch_values(&patch, &mut s).unwrap();
        assert!(s.hud_enabled);
    }

    #[test]
    fn an_older_settings_file_still_loads_and_re_saves() {
        // Validation item: the GPUI build must accept a `settings.json` written
        // by the Tauri build. This blob is the 1.4.2 shape *minus* the fields
        // added later, so it also proves the `#[serde(default)]` attributes do
        // their job.
        let old = r#"{
            "bufferSeconds": 45,
            "targetFps": 120,
            "bitrateKbps": 24000,
            "codec": "h264",
            "monitorIndex": 1,
            "captureSystemAudio": true,
            "captureMicrophone": false,
            "outputDir": "C:\\Users\\me\\Videos\\YAScreenClipper",
            "hotkeySave": "Alt+C",
            "hotkeyToggle": "Alt+Shift+C",
            "openTrimmerAfterSave": true,
            "minimizeToTray": true,
            "autostartBuffer": false,
            "playSaveSound": true
        }"#;
        let parsed: Settings = serde_json::from_str(old).expect("old settings load");
        assert_eq!(parsed.buffer_seconds, 45);
        assert_eq!(parsed.hotkey_save, "Alt+C");
        assert_eq!(parsed.codec, Codec::H264);
        // Defaults fill in everything the old file did not have.
        assert_eq!(parsed.game_volume, 100);
        assert_eq!(parsed.eco_battery_threshold_pct, 30);
        assert_eq!(parsed.rate_control, RateControl::Cbr);
        assert_eq!(parsed.gop_seconds, 1);
        assert_eq!(parsed.quality_level, 80);
        assert!(parsed.organize_by_game, "defaults to true, as before");

        // And the round trip keeps the camelCase shape an older build reads.
        let resaved = serde_json::to_string(&parsed).unwrap();
        assert!(resaved.contains("\"bufferSeconds\":45"));
        assert!(resaved.contains("\"hotkeyToggle\":\"Alt+Shift+C\""));
        assert!(resaved.contains("\"rateControl\":\"cbr\""));
        let reparsed: Settings = serde_json::from_str(&resaved).unwrap();
        assert_eq!(reparsed.buffer_seconds, parsed.buffer_seconds);
    }

    #[test]
    fn saving_without_an_armed_buffer_is_an_error_not_a_panic() {
        let (state, _dir) = temp_state("unarmed");
        // `game_override` bypasses the privacy check, so this reaches the
        // engine itself: an idle engine has no ring and must fail cleanly.
        let err = state
            .save_instant_replay(None, SaveTrigger::Ui, Some("cs2.exe".into()))
            .expect_err("idle engine cannot flush");
        assert!(matches!(err, SaveError::Engine(RecorderError::NotRunning)), "{err}");
    }

    // ------------------------------------------------------- start-up

    #[test]
    fn a_normal_launch_does_not_rewrite_the_settings() {
        let (_, dir) = temp_state("launch");
        // The first launch added the stock profiles.
        let path = dir.join("settings.json");
        let seeded = std::fs::read(&path).unwrap();
        assert!(String::from_utf8_lossy(&seeded).contains("competitivo"));

        // Any rewrite would normalise this extra whitespace away.
        let mut marked = seeded.clone();
        marked.extend_from_slice(b"\n\n\n");
        std::fs::write(&path, &marked).unwrap();
        let state = open_in(&dir);
        assert_eq!(std::fs::read(&path).unwrap(), marked);
        assert_eq!(state.settings_problem, None);
    }

    // ------------------------------------------------------- settings

    #[test]
    fn a_failed_save_undoes_the_whole_patch() {
        let (state, dir) = temp_state("undo");
        let os = Recorder::default();
        let mut hotkeys = hotkeys(&os);
        let before = state.settings_snapshot();
        let file = std::fs::read(dir.join("settings.json")).unwrap();
        break_saving(&dir);

        let mut autostart = Vec::new();
        let result = state.update_settings(
            SettingsPatch {
                buffer_seconds: Some(120),
                game_volume: Some(10),
                hotkey_save: Some("Ctrl+Alt+F9".into()),
                hotkey_toggle: Some("Ctrl+Alt+F10".into()),
                launch_at_startup: Some(true),
                ..Default::default()
            },
            &mut hotkeys,
            &mut |on| {
                autostart.push(on);
                Ok(())
            },
        );

        assert!(result.is_err());
        assert_eq!(state.settings_snapshot(), before);
        assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), file);
        assert!(os.holds("Alt+C") && os.holds("Alt+Shift+C"));
        assert!(!os.holds("Ctrl+Alt+F9") && !os.holds("Ctrl+Alt+F10"));
        assert_eq!(autostart, [true, false], "switched on, then back off");
        assert_ne!(state.engine.config().game_volume, 10);
    }

    #[test]
    fn a_step_that_fails_midway_undoes_the_earlier_ones() {
        let (state, _dir) = temp_state("midway");
        let before = state.settings_snapshot();

        // The second combo belongs to another app.
        let os = Recorder::with_taken(&["Ctrl+Alt+F10"]);
        let mut keys = hotkeys(&os);
        let patch = SettingsPatch {
            codec: Some(Codec::Hevc),
            hotkey_save: Some("Ctrl+Alt+F9".into()),
            hotkey_toggle: Some("Ctrl+Alt+F10".into()),
            ..Default::default()
        };
        assert!(state
            .update_settings(patch, &mut keys, &mut |_| Ok(()))
            .is_err());
        assert_eq!(state.settings_snapshot(), before);
        assert!(os.holds("Alt+C") && !os.holds("Ctrl+Alt+F9"));

        // The registry is locked. There is nothing to undo there.
        let mut calls = 0;
        let patch = SettingsPatch {
            hotkey_save: Some("Ctrl+Alt+F9".into()),
            launch_at_startup: Some(true),
            ..Default::default()
        };
        assert!(state
            .update_settings(patch, &mut keys, &mut |_| {
                calls += 1;
                Err("locked".into())
            })
            .is_err());
        assert_eq!(calls, 1);
        assert_eq!(state.settings_snapshot(), before);
        assert!(os.holds("Alt+C") && !os.holds("Ctrl+Alt+F9"));

        // A later, unrelated change must not carry any of it to disk.
        let saved = update(
            &state,
            SettingsPatch {
                mic_volume: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            saved,
            Settings {
                mic_volume: 50,
                ..before
            }
        );
    }

    #[test]
    fn a_saved_patch_reaches_the_file_the_engine_and_the_hotkeys() {
        let (state, dir) = temp_state("applied");
        let os = Recorder::default();
        let mut hotkeys = hotkeys(&os);
        state
            .update_settings(
                SettingsPatch {
                    buffer_seconds: Some(120),
                    hotkey_toggle: Some("Ctrl+Alt+F10".into()),
                    ..Default::default()
                },
                &mut hotkeys,
                &mut |_| panic!("the patch does not mention autostart"),
            )
            .unwrap();
        assert_eq!(state.engine.config().buffer_seconds, 120);
        // The combo went to the action the patch named.
        assert!(os.holds("Alt+C") && os.holds("Ctrl+Alt+F10"));
        assert!(!os.holds("Alt+Shift+C"));
        let reopened = open_in(&dir).settings_snapshot();
        assert_eq!(reopened, state.settings_snapshot());
    }

    // ------------------------------------------------------- ECO

    #[test]
    fn eco_survives_a_rearm_and_a_settings_change() {
        let (state, _dir) = temp_state("eco");
        update(
            &state,
            SettingsPatch {
                adaptive_eco: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let live = || state.engine.config().buffer_seconds;

        state.set_eco_active(true);
        assert_eq!(live(), ECO_BUFFER_SECONDS);
        // What a start or restart would install.
        assert_eq!(state.effective_config().buffer_seconds, ECO_BUFFER_SECONDS);

        // A new length is saved, but ECO still caps what is live.
        let longer = SettingsPatch {
            buffer_seconds: Some(120),
            ..Default::default()
        };
        assert_eq!(update(&state, longer).unwrap().buffer_seconds, 120);
        assert_eq!(live(), ECO_BUFFER_SECONDS);

        state.set_eco_active(false);
        assert_eq!(live(), 120);

        // Switching the feature off restores the buffer without waiting for
        // the ECO loop.
        state.set_eco_active(true);
        let off = SettingsPatch {
            adaptive_eco: Some(false),
            ..Default::default()
        };
        update(&state, off).unwrap();
        assert_eq!(live(), 120);
    }

    // ------------------------------------------------------- retention

    const OLD_CLIP: &str = "YAScreenClipper_2020-01-02_03-04-05.mp4";
    const OLD_FAVORITE: &str = "YAScreenClipper_2020-01-02_03-04-06.mp4";

    /// Every file made here is "older" than this.
    fn tomorrow() -> i64 {
        (chrono::Utc::now() + chrono::Duration::days(1)).timestamp_millis()
    }

    #[test]
    fn retention_only_deletes_generated_clips_that_are_not_favourites() {
        let (state, dir) = temp_state("retention");
        let game = dir.join("clips").join("cs2");
        std::fs::create_dir_all(&game).unwrap();
        let file = |name: &str| {
            let path = game.join(name);
            std::fs::write(&path, b"x").unwrap();
            path
        };
        let personal = file("holiday.mp4");
        let renamed = file("ace on mirage.mp4");
        let favorite = file(OLD_FAVORITE);
        let clip = file(OLD_CLIP);
        state
            .set_clip_favorite(&favorite.to_string_lossy(), true)
            .unwrap();

        // Too new to touch.
        assert_eq!(state.cleanup_old_clips(7), Ok(0));
        assert!(clip.exists());

        assert_eq!(state.delete_clips_before(tomorrow()), Ok(1));
        assert!(!clip.exists());
        for kept in [personal, renamed, favorite] {
            assert!(kept.exists(), "{} must survive", kept.display());
        }
    }

    #[test]
    fn retention_deletes_nothing_when_favourites_are_unknown() {
        let (_, dir) = temp_state("retention-unknown");
        std::fs::write(dir.join("clip_meta.json"), b"{\"entries\":").unwrap();
        let clip = dir.join("clips").join(OLD_CLIP);
        std::fs::write(&clip, b"x").unwrap();
        let state = open_in(&dir);
        assert!(state.delete_clips_before(tomorrow()).is_err());
        assert!(clip.exists());
    }
}

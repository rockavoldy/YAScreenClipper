//! User settings. Stored as a single JSON file next to the executable's
//! app-data folder. No cloud, no account, no telemetry: the only network request
//! is the update check, and only when the user asks for it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::foreground;
use crate::media::recorder::{default_output_dir, Codec, RateControl, RecorderConfig};

/// One per-game capture preset (ShadowPlay style). Applying a profile copies
/// its capture values into the global settings; the buffer window applies to
/// the running engine immediately, while fps/bitrate/codec take effect on the
/// next engine start (the settings panel restarts it automatically).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaptureProfile {
    /// Stable slug, e.g. "competitivo".
    pub id: String,
    pub name: String,
    pub buffer_seconds: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
}

/// Maps a foreground executable to a profile. Keys on the exe name so the
/// match is exact and cheap (no fuzzy matching on window titles).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProfileMapEntry {
    pub profile_id: String,
    /// Lowercase executable name, e.g. "cs2.exe".
    pub exe_name: String,
}

/// The user's own answer to "is this app a game?", which beats every guess in
/// [`crate::policy::game`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GameOverride {
    /// Lowercase executable name, e.g. "cs2.exe".
    pub exe_name: String,
    pub is_game: bool,
}

/// Everything the user can change.
///
/// `serde(default)` on the whole struct: a key missing from the file takes its
/// value from [`Settings::default`] instead of failing the entire load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub buffer_seconds: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
    /// Encoder rate control: CBR (default), VBR, or constant quality (CQ).
    pub rate_control: RateControl,
    /// Seconds between key frames, 1-10. Longer compresses better.
    pub gop_seconds: u32,
    /// CQ target, 1-100 (higher = better/slower). Only used for CQ.
    pub quality_level: u32,
    pub monitor_index: u32,
    pub capture_system_audio: bool,
    pub capture_microphone: bool,
    pub output_dir: String,
    pub hotkey_save: String,
    pub hotkey_toggle: String,
    pub open_trimmer_after_save: bool,
    pub minimize_to_tray: bool,
    pub autostart_buffer: bool,
    pub play_save_sound: bool,
    /// Keep the control deck pinned above full-screen games.
    pub always_on_top: bool,
    /// Per-game capture profiles. Seeded with three stock presets on first run.
    pub profiles: Vec<CaptureProfile>,
    /// Foreground exe → profile mapping (auto-switch).
    pub profile_map: Vec<ProfileMapEntry>,
    /// When true, the mapped profile follows the game that has focus.
    pub auto_switch_profiles: bool,
    /// Launch YAScreenClipper hidden to tray at Windows sign-in.
    pub launch_at_startup: bool,
    /// Delete clips older than N days at launch (0 = keep everything).
    pub auto_cleanup_days: u32,
    /// Save clips into per-game subfolders and tag them with the game.
    pub organize_by_game: bool,
    /// When the foreground game leaves focus, save its last 30 s automatically.
    pub autosave_on_game_exit: bool,
    /// Show the small always-on-top recording indicator while armed.
    pub hud_enabled: bool,
    /// Privacy mode: while anything but a game has focus, the buffer is cleared
    /// and nothing is stored. If Windows can't identify the focused app,
    /// recording goes on, see [`crate::policy::game`].
    pub privacy_pause_when_unfocused: bool,
    /// System (game) audio volume in the mix, 0-100. Applies live.
    pub game_volume: u32,
    /// Microphone volume in the mix, 0-100. Applies live.
    pub mic_volume: u32,
    /// Adaptive capture (ECO): on battery or under memory pressure the deck
    /// shrinks the rolling buffer live. Invisible when off.
    pub adaptive_eco: bool,
    /// Battery % at or below which ECO kicks in while on battery.
    pub eco_battery_threshold_pct: u32,
    /// Free physical RAM (GiB) below which ECO kicks in.
    pub eco_ram_free_gbs: u32,
    /// Last user-dragged HUD position (physical screen coords). `None` means
    /// auto-anchor to the deck's bottom-right corner on show.
    pub hud_position: Option<(i32, i32)>,
    /// Apps the user has marked as a game or not a game.
    pub game_overrides: Vec<GameOverride>,
}

impl Default for CaptureProfile {
    fn default() -> Self {
        let base = RecorderConfig::default();
        Self {
            id: String::new(),
            name: String::new(),
            buffer_seconds: base.buffer_seconds,
            target_fps: base.target_fps,
            bitrate_kbps: base.bitrate_kbps,
            codec: base.codec,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            buffer_seconds: 60,
            target_fps: 60,
            bitrate_kbps: 12_000,
            codec: Codec::H264,
            rate_control: RateControl::Cbr,
            gop_seconds: 1,
            quality_level: 80,
            monitor_index: 0,
            capture_system_audio: true,
            capture_microphone: false,
            output_dir: default_output_dir().to_string_lossy().to_string(),
            hotkey_save: "Alt+C".into(),
            hotkey_toggle: "Alt+Shift+C".into(),
            open_trimmer_after_save: true,
            minimize_to_tray: true,
            autostart_buffer: true,
            play_save_sound: true,
            always_on_top: false,
            profiles: Vec::new(),
            profile_map: Vec::new(),
            auto_switch_profiles: false,
            launch_at_startup: false,
            auto_cleanup_days: 0,
            organize_by_game: true,
            autosave_on_game_exit: false,
            hud_enabled: false,
            privacy_pause_when_unfocused: false,
            game_volume: 100,
            mic_volume: 100,
            adaptive_eco: false,
            eco_battery_threshold_pct: 30,
            eco_ram_free_gbs: 4,
            hud_position: None,
            game_overrides: Vec::new(),
        }
    }
}

impl Settings {
    /// Seeds the three stock profiles on first run. The "default" one mirrors
    /// whatever the user's global capture settings currently are, so applying
    /// it later is a true "back to my baseline" action. Returns whether it
    /// changed anything.
    pub fn seed_default_profiles(&mut self) -> bool {
        if !self.profiles.is_empty() {
            return false;
        }
        self.profiles = vec![
            CaptureProfile {
                id: "default".into(),
                name: "Default".into(),
                buffer_seconds: self.buffer_seconds,
                target_fps: self.target_fps,
                bitrate_kbps: self.bitrate_kbps,
                codec: self.codec,
            },
            CaptureProfile {
                id: "competitivo".into(),
                name: "Competitivo".into(),
                buffer_seconds: 30,
                target_fps: 60,
                bitrate_kbps: 12_000,
                codec: Codec::H264,
            },
            CaptureProfile {
                id: "cine".into(),
                name: "Cine".into(),
                buffer_seconds: 120,
                target_fps: 60,
                bitrate_kbps: 25_000,
                codec: Codec::Hevc,
            },
        ];
        true
    }

    pub fn profile_by_id(&self, id: &str) -> Option<&CaptureProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// The profile mapped to `exe` (case-insensitive match), if any.
    pub fn profile_for_exe(&self, exe: &str) -> Option<&CaptureProfile> {
        let exe = exe.to_ascii_lowercase();
        self.profile_map
            .iter()
            .find(|m| m.exe_name.to_ascii_lowercase() == exe)
            .and_then(|m| self.profile_by_id(&m.profile_id))
    }

    /// The profile that should be live right now under auto-switch: the one
    /// mapped to the game currently in the foreground, if any.
    pub fn active_profile(&self) -> Option<&CaptureProfile> {
        if !self.auto_switch_profiles {
            return None;
        }
        self.profile_for_exe(&foreground::foreground_exe()?)
    }

    /// Copies a profile's capture values into the global settings.
    pub fn apply_profile_values(&mut self, profile: &CaptureProfile) {
        self.buffer_seconds = profile.buffer_seconds.clamp(5, 600);
        self.target_fps = profile.target_fps.clamp(24, 240);
        self.bitrate_kbps = profile.bitrate_kbps.clamp(1_000, 150_000);
        self.codec = profile.codec;
    }

    /// RecorderConfig for a specific profile (used at launch when the
    /// auto-switch profile should be armed from the very first frame).
    pub fn to_profile_config(&self, profile: &CaptureProfile) -> RecorderConfig {
        let mut cfg = self.to_recorder_config();
        cfg.buffer_seconds = profile.buffer_seconds.clamp(5, 600);
        cfg.target_fps = profile.target_fps.clamp(24, 240);
        cfg.bitrate_kbps = profile.bitrate_kbps.clamp(1_000, 150_000);
        cfg.codec = profile.codec;
        cfg
    }

    pub fn to_recorder_config(&self) -> RecorderConfig {
        RecorderConfig {
            buffer_seconds: self.buffer_seconds.clamp(5, 600),
            target_fps: self.target_fps.clamp(24, 240),
            width: 0,
            height: 0,
            bitrate_kbps: self.bitrate_kbps.clamp(1_000, 150_000),
            codec: self.codec,
            rate_control: self.rate_control,
            gop_seconds: self.gop_seconds.clamp(1, 10),
            quality_level: self.quality_level.clamp(1, 100),
            monitor_index: self.monitor_index,
            capture_system_audio: self.capture_system_audio,
            capture_microphone: self.capture_microphone,
            game_volume: self.game_volume.clamp(0, 100),
            mic_volume: self.mic_volume.clamp(0, 100),
            output_dir: PathBuf::from(&self.output_dir),
            output_subfolder: None,
        }
    }

    pub fn config_path() -> PathBuf {
        #[cfg(windows)]
        {
            if let Ok(appdata) = std::env::var("APPDATA") {
                return PathBuf::from(appdata).join("YAScreenClipper").join("settings.json");
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = std::env::var_os("HOME") {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("YAScreenClipper")
                    .join("settings.json");
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
                return PathBuf::from(xdg).join("yascreenclipper").join("settings.json");
            }
            if let Some(home) = std::env::var_os("HOME") {
                return PathBuf::from(home)
                    .join(".config")
                    .join("yascreenclipper")
                    .join("settings.json");
            }
        }
        std::env::temp_dir().join("YAScreenClipper").join("settings.json")
    }
}

/// Where the settings live on disk.
///
/// The one rule: a file whose contents could not be used is never overwritten.
pub struct SettingsStore {
    path: PathBuf,
    /// Why saving is off for this session, if it is: the file exists but could
    /// neither be read nor moved aside, so writing would destroy it.
    blocked: Option<String>,
}

/// Result of [`SettingsStore::load`].
pub struct LoadedSettings {
    pub store: SettingsStore,
    pub settings: Settings,
    /// Set when the file existed but defaults are in use instead.
    pub problem: Option<String>,
}

impl SettingsStore {
    /// Reads `path`. Only a missing file means "use the defaults" silently.
    pub fn load(path: PathBuf) -> LoadedSettings {
        let (settings, blocked, problem) = match std::fs::read(&path) {
            Ok(raw) => match serde_json::from_slice(&raw) {
                Ok(settings) => (settings, None, None),
                Err(e) => {
                    log::warn!("[yascreenclipper] settings parse error: {e}");
                    match set_aside(&path) {
                        Ok(kept_as) => (
                            Settings::default(),
                            None,
                            Some(format!(
                                "settings.json was damaged, so defaults are in use. The original is kept as {kept_as}."
                            )),
                        ),
                        Err(e) => blocked_by(&e),
                    }
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Settings::default(), None, None),
            Err(e) => blocked_by(&e),
        };
        LoadedSettings {
            store: Self { path, blocked },
            settings,
            problem,
        }
    }

    /// Whether the settings in use are stand-ins for a file that could not be
    /// read, and changes cannot be saved.
    pub fn is_blocked(&self) -> bool {
        self.blocked.is_some()
    }

    pub fn save(&self, settings: &Settings) -> Result<(), String> {
        if let Some(reason) = &self.blocked {
            return Err(reason.clone());
        }
        let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
        crate::atomic_file::write(&self.path, json.as_bytes()).map_err(|e| e.to_string())
    }
}

fn blocked_by(e: &std::io::Error) -> (Settings, Option<String>, Option<String>) {
    log::warn!("[yascreenclipper] settings.json is unreadable: {e}");
    let reason = format!(
        "settings.json could not be read, so changes cannot be saved. Restart to try again. ({e})"
    );
    (Settings::default(), Some(reason.clone()), Some(reason))
}

/// Renames a damaged file to `<name>.bad`, or `<name>.bad2` and so on if an
/// earlier one is still there. Returns the new file name.
fn set_aside(path: &Path) -> std::io::Result<String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut kept_as = format!("{name}.bad");
    let mut n = 2;
    while path.with_file_name(&kept_as).exists() {
        kept_as = format!("{name}.bad{n}");
        n += 1;
    }
    std::fs::rename(path, path.with_file_name(&kept_as))?;
    Ok(kept_as)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A settings path in a fresh temp folder; never the real one.
    fn temp_settings(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yascreenclipper-settings-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    fn customised() -> Settings {
        Settings {
            buffer_seconds: 90,
            hotkey_save: "Ctrl+F9".into(),
            ..Settings::default()
        }
    }

    #[test]
    fn a_missing_file_gives_defaults_silently() {
        let loaded = SettingsStore::load(temp_settings("missing"));
        assert_eq!(loaded.settings, Settings::default());
        assert_eq!(loaded.problem, None);
        assert!(!loaded.store.is_blocked());
    }

    #[test]
    fn settings_round_trip() {
        let path = temp_settings("roundtrip");
        SettingsStore::load(path.clone())
            .store
            .save(&customised())
            .unwrap();
        let loaded = SettingsStore::load(path);
        assert_eq!(loaded.settings, customised());
        assert_eq!(loaded.problem, None);
    }

    #[test]
    fn a_truncated_file_is_kept_and_reported() {
        let path = temp_settings("truncated");
        let full = serde_json::to_vec_pretty(&customised()).unwrap();
        let half = &full[..full.len() / 2];
        std::fs::write(&path, half).unwrap();

        let loaded = SettingsStore::load(path.clone());
        assert_eq!(loaded.settings, Settings::default());
        assert!(loaded.problem.unwrap().contains("settings.json.bad"));

        // The app goes on and saves; the original survives.
        loaded.store.save(&Settings::default()).unwrap();
        let kept = path.with_file_name("settings.json.bad");
        assert_eq!(std::fs::read(&kept).unwrap(), half);

        // So does a second damaged file, and the first is not replaced.
        std::fs::write(&path, b"\0\0\0\0").unwrap();
        let loaded = SettingsStore::load(path.clone());
        assert!(loaded.problem.unwrap().contains("settings.json.bad2"));
        assert_eq!(std::fs::read(&kept).unwrap(), half);
    }

    #[test]
    fn an_unreadable_file_is_never_written_over() {
        // A folder in its place: it exists, and reading it fails.
        let path = temp_settings("unreadable");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"x").unwrap();

        let loaded = SettingsStore::load(path.clone());
        assert!(loaded.store.is_blocked());
        assert!(loaded.problem.unwrap().contains("could not be read"));
        assert!(loaded.store.save(&customised()).is_err());
        assert!(path.join("inside").exists());
    }

    #[test]
    fn any_missing_key_falls_back_to_its_own_default() {
        let full = serde_json::to_value(customised()).unwrap();
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        for key in full.as_object().unwrap().keys() {
            let mut partial = full.clone();
            partial.as_object_mut().unwrap().remove(key);
            let parsed: Settings = serde_json::from_value(partial)
                .unwrap_or_else(|e| panic!("{key} missing resets everything: {e}"));

            let mut expected = full.clone();
            expected[key] = defaults[key].clone();
            assert_eq!(serde_json::to_value(parsed).unwrap(), expected, "{key}");
        }
    }

    #[test]
    fn an_incomplete_profile_does_not_reset_everything() {
        let parsed: Settings = serde_json::from_str(
            r#"{"bufferSeconds": 90, "profiles": [{"id": "mine"}], "profileMap": [{"exeName": "cs2.exe"}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.buffer_seconds, 90);
        assert_eq!(parsed.profiles[0].id, "mine");
        assert_eq!(parsed.profiles[0].target_fps, 60);
    }

    #[test]
    fn stock_profiles_are_seeded_once() {
        let mut s = Settings::default();
        assert!(s.seed_default_profiles());
        assert!(!s.seed_default_profiles());
        assert_eq!(s.profiles.len(), 3);
    }
}

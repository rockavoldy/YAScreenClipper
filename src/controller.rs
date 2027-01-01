//! What the app does, without a window.
//!
//! Buttons, the tray, hotkeys, the background loops and the launch code all ask
//! the [`Controller`] for things. It decides, keeps the [`Snapshot`] the window
//! shows, and answers with [`Effect`]s: whatever has to happen outside of it.
//! `runtime::driver` carries those out. Nothing in here knows about GPUI, so
//! the tests need no window.
//!
//! # One operation at a time
//!
//! Arming, disarming, restarting the encoder and saving each need the engine to
//! themselves. The controller starts one and turns down the rest until it is
//! done, whoever asks. Encoder settings changed in the meantime are not lost:
//! one restart follows, however many changes there were.

use std::path::PathBuf;
use std::sync::Arc;

use crate::foreground::ForegroundApp;
use crate::format;
use crate::media::recorder::{ClipWriteResult, EngineStats, RecorderError};
use crate::platform::gamepad::GamepadButton;
use crate::platform::hotkeys::{self, HotkeyAction, Registered};
use crate::platform::update::{self, UpdateCheck};
use crate::policy::game::remember_app;
use crate::power::PowerState;
use crate::settings::Settings;
use crate::state::{AppState, SaveError, SaveTrigger, SettingsPatch};

/// Auto-saves flush this much of the ring.
const AUTOSAVE_SECONDS: f32 = 30.0;

/// What a click, a tray item or a hotkey asks for. Routing all of them through
/// one enum keeps them from drifting apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Arm,
    Disarm,
    ToggleArm,
    /// SAVE from the deck.
    SaveReplay,
    /// "Save replay" from the tray menu.
    TraySaveReplay,
    SaveLast30,
    /// "Save last 30 s" from the tray menu (the deck button uses `SaveLast30`).
    TraySaveLast30,
    ShowWindow,
    OpenClipsFolder,
    CheckForUpdates,
    SimulateDeviceLoss,
    Quit,
    Hotkey(HotkeyAction),
}

/// Tone of the status line. The copy/tone pairing is a user-visible contract
/// ("saved" is positive, "privacy blocked" is an error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Err,
    Info,
}

/// The latest event, shown as one line until the next one replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub tone: Tone,
    pub title: String,
    pub body: String,
}

/// Everything the window shows that is not its own view state.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub stats: EngineStats,
    pub settings: Settings,
    pub power: Option<PowerState>,
    /// Apps that had focus lately, newest first. The settings page lists them
    /// so the user can correct what counts as a game.
    pub recent_apps: Vec<ForegroundApp>,
    /// `None` until something happened.
    pub status: Option<Status>,
    /// An operation is running.
    pub busy: bool,
    /// Which hotkey is waiting for its new combo, if any.
    pub recording_hotkey: Option<HotkeyAction>,
    /// Outcome of the last update check, shown next to the version.
    pub update_status: String,
    pub update_failed: bool,
}

/// Something the controller wants done outside of it.
pub enum Effect {
    /// Run this off the UI thread, then hand the result to
    /// [`Controller::finish`].
    Run(Job),
    /// Show the window and bring it to the front.
    ShowWindow,
    SetTopmost(bool),
    /// Open the folder in Explorer, creating it if needed.
    OpenFolder(PathBuf),
    ToastSaved {
        file_name: String,
        duration_seconds: f32,
        trigger: SaveTrigger,
    },
    /// For what the user must know even while the window is hidden.
    ToastProblem(String),
    PlaySaveSound,
    Quit,
}

/// Blocking work. Holds what it needs, so it can run on any thread.
pub struct Job {
    state: Arc<AppState>,
    work: Work,
}

#[derive(Debug, Clone, PartialEq)]
enum Work {
    Arm { at_launch: bool },
    Disarm,
    Restart,
    Save(SaveRequest),
    CheckForUpdates,
}

#[derive(Debug, Clone, PartialEq)]
struct SaveRequest {
    /// `None` saves the whole buffer.
    max_seconds: Option<f32>,
    trigger: SaveTrigger,
    /// The game that just closed, for auto-save.
    game: Option<String>,
    /// Bring the window up afterwards, if that cannot disturb a game.
    raise: bool,
}

/// What a [`Job`] came back with.
pub struct Done(Outcome);

enum Outcome {
    Armed {
        at_launch: bool,
        result: Result<EngineStats, String>,
    },
    Disarmed(EngineStats),
    Restarted(Result<EngineStats, String>),
    Saved {
        request: SaveRequest,
        result: Result<ClipWriteResult, SaveError>,
        safe_to_raise: bool,
        stats: EngineStats,
    },
    UpdateChecked(Result<UpdateCheck, String>),
}

impl Job {
    /// Blocking: a save can take a second. Never call it on the UI thread.
    pub fn run(self) -> Done {
        let state = &self.state;
        Done(match self.work {
            Work::Arm { at_launch } => Outcome::Armed {
                at_launch,
                result: state.start_replay_buffer(),
            },
            Work::Disarm => Outcome::Disarmed(state.stop_replay_buffer()),
            Work::Restart => Outcome::Restarted(state.restart_replay_buffer()),
            Work::Save(request) => Outcome::Saved {
                result: state.save_instant_replay(request.max_seconds, request.game.clone()),
                safe_to_raise: crate::state::safe_to_raise(),
                stats: state.engine_stats(),
                request,
            },
            Work::CheckForUpdates => {
                Outcome::UpdateChecked(update::check(env!("CARGO_PKG_VERSION")))
            }
        })
    }
}

pub struct Controller {
    state: Arc<AppState>,
    hotkeys: Registered,
    /// Writes the registry, which is why tests inject it.
    set_autostart: fn(bool) -> Result<(), String>,
    snapshot: Snapshot,
    /// Encoder settings changed while an operation was running.
    restart_wanted: bool,
    checking_for_updates: bool,
    /// Title and body of everything that went wrong while starting up.
    startup_problems: Vec<(&'static str, String)>,
}

impl Controller {
    /// Must be created on the thread that owns the hotkey manager, and stay
    /// there.
    pub fn new(
        state: Arc<AppState>,
        hotkeys: Registered,
        set_autostart: fn(bool) -> Result<(), String>,
    ) -> Self {
        let snapshot = Snapshot {
            stats: state.engine_stats(),
            settings: state.settings_snapshot(),
            power: None,
            recent_apps: Vec::new(),
            status: None,
            busy: false,
            recording_hotkey: None,
            update_status: "Not checked yet".to_string(),
            update_failed: false,
        };
        Self {
            state,
            hotkeys,
            set_autostart,
            snapshot,
            restart_wanted: false,
            checking_for_updates: false,
            startup_problems: Vec::new(),
        }
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    // -----------------------------------------------------------------------
    // Requests
    // -----------------------------------------------------------------------

    /// Single entry point for buttons, tray items and hotkeys.
    pub fn handle(&mut self, intent: Intent) -> Vec<Effect> {
        let save = |max_seconds, trigger, raise| {
            Work::Save(SaveRequest {
                max_seconds,
                trigger,
                game: None,
                raise,
            })
        };
        match intent {
            Intent::Arm => self.begin(Work::Arm { at_launch: false }),
            Intent::Disarm => self.begin(Work::Disarm),
            Intent::ToggleArm | Intent::Hotkey(HotkeyAction::Toggle) => {
                let work = if self.state.is_armed() {
                    Work::Disarm
                } else {
                    Work::Arm { at_launch: false }
                };
                self.begin(work)
            }
            Intent::SaveReplay => self.begin(save(None, SaveTrigger::Ui, false)),
            Intent::Hotkey(HotkeyAction::Save) => {
                self.begin(save(None, SaveTrigger::Hotkey, true))
            }
            Intent::TraySaveReplay => self.begin(save(None, SaveTrigger::Tray, true)),
            Intent::SaveLast30 => self.begin(save(Some(30.0), SaveTrigger::Ui, false)),
            Intent::TraySaveLast30 => self.begin(save(Some(30.0), SaveTrigger::Tray, false)),
            Intent::ShowWindow => vec![Effect::ShowWindow],
            Intent::OpenClipsFolder => vec![Effect::OpenFolder(self.state.output_dir())],
            Intent::CheckForUpdates => self.check_for_updates(),
            Intent::SimulateDeviceLoss => {
                self.state.engine.simulate_device_loss();
                self.warn("Device loss simulated", "The engine should recover on its own.");
                Vec::new()
            }
            // The engine is stopped by the `on_app_quit` handler in `app`, which
            // every exit path goes through.
            Intent::Quit => vec![Effect::Quit],
        }
    }

    /// Starts an operation, unless one is running. Turning it down here is what
    /// keeps a mashed Alt+C from queueing four saves.
    fn begin(&mut self, work: Work) -> Vec<Effect> {
        if self.snapshot.busy {
            self.warn("One moment", "A save or engine change is already running.");
            return Vec::new();
        }
        self.snapshot.busy = true;
        vec![self.job(work)]
    }

    fn job(&self, work: Work) -> Effect {
        Effect::Run(Job {
            state: Arc::clone(&self.state),
            work,
        })
    }

    /// Arms the buffer if the settings say so. Success stays quiet, so it does
    /// not hide a start-up problem.
    pub fn arm_at_launch(&mut self) -> Vec<Effect> {
        if !self.snapshot.settings.autostart_buffer {
            return Vec::new();
        }
        self.begin(Work::Arm { at_launch: true })
    }

    /// `game` just closed or lost focus.
    ///
    /// Does nothing while an operation is running, and says nothing about it:
    /// the user did not ask. A save has the footage already, and anything else
    /// empties the buffer.
    pub fn autosave(&mut self, game: String) -> Vec<Effect> {
        if self.snapshot.busy || !self.state.is_armed() {
            return Vec::new();
        }
        self.begin(Work::Save(SaveRequest {
            max_seconds: Some(AUTOSAVE_SECONDS),
            trigger: SaveTrigger::Autosave,
            game: Some(game),
            raise: false,
        }))
    }

    /// Applies a patch, all-or-nothing: see [`AppState::update_settings`].
    pub fn change_settings(&mut self, patch: SettingsPatch) -> Vec<Effect> {
        let before = self.state.effective_config();
        let topmost = patch.always_on_top;

        let result =
            self.state
                .update_settings(patch, &mut self.hotkeys, &mut self.set_autostart);
        match result {
            Ok(settings) => self.snapshot.settings = settings,
            Err(e) => {
                self.error("Settings not saved", &e);
                return Vec::new();
            }
        }

        let mut effects: Vec<Effect> = topmost.map(Effect::SetTopmost).into_iter().collect();
        // Compared, not read off the patch: choosing what is already selected
        // must not empty the buffer.
        if !before.needs_restart(&self.state.effective_config()) {
            self.info("Settings saved", "Applied immediately.");
        } else if self.snapshot.busy {
            self.restart_wanted = true;
            self.info("Settings saved", "Restarting the encoder…");
        } else if self.state.is_armed() {
            // fps, bitrate, codec, monitor and audio are fixed when the engine
            // starts, so it has to start again.
            self.info("Settings saved", "Restarting the encoder…");
            effects.extend(self.begin(Work::Restart));
        } else {
            self.info("Settings saved", "Applies the next time the buffer is armed.");
        }
        effects
    }

    fn check_for_updates(&mut self) -> Vec<Effect> {
        if std::mem::replace(&mut self.checking_for_updates, true) {
            return Vec::new();
        }
        self.snapshot.update_status = "Checking…".to_string();
        self.snapshot.update_failed = false;
        vec![self.job(Work::CheckForUpdates)]
    }

    // -----------------------------------------------------------------------
    // Results
    // -----------------------------------------------------------------------

    /// Takes the result of a [`Job`].
    pub fn finish(&mut self, done: Done) -> Vec<Effect> {
        let mut effects = Vec::new();
        // After a failed restart the engine is down but still meant to run, so
        // newer settings deserve another try.
        let mut restart_if_wanted = false;
        match done.0 {
            Outcome::UpdateChecked(result) => {
                self.on_update_checked(result);
                return effects;
            }
            Outcome::Armed { at_launch, result } => {
                effects.extend(self.on_armed(at_launch, result));
            }
            Outcome::Disarmed(stats) => {
                self.snapshot.stats = stats;
                self.info("Buffer disarmed", "Nothing is being recorded.");
            }
            Outcome::Restarted(result) => {
                restart_if_wanted = true;
                self.on_restarted(result);
            }
            Outcome::Saved {
                request,
                result,
                safe_to_raise,
                stats,
            } => {
                self.snapshot.stats = stats;
                match result {
                    Ok(clip) => effects = self.on_saved(request, clip, safe_to_raise),
                    Err(e) => effects.extend(self.on_save_failed(request.trigger, e)),
                }
            }
        }

        self.snapshot.busy = false;
        if std::mem::take(&mut self.restart_wanted)
            && (restart_if_wanted || self.state.is_armed())
        {
            effects.extend(self.begin(Work::Restart));
        }
        effects
    }

    fn on_armed(
        &mut self,
        at_launch: bool,
        result: Result<EngineStats, String>,
    ) -> Option<Effect> {
        match result {
            Ok(stats) => {
                // Not left to the next 250 ms tick: that makes the button feel
                // dead.
                self.snapshot.stats = stats;
                if at_launch {
                    log::info!("[yascreenclipper] buffer armed at launch");
                } else {
                    self.info("Buffer armed", "Recording the rolling window.");
                }
            }
            Err(e) if at_launch => {
                log::warn!("[yascreenclipper] could not arm at launch: {e}");
                // The window may be hidden, and the user expects a recording.
                let toast = format!("Nothing is being recorded: {e}");
                self.startup_problem("Could not arm the buffer", e);
                return Some(Effect::ToastProblem(toast));
            }
            Err(e) => self.error("Could not arm the buffer", &e),
        }
        None
    }

    fn on_restarted(&mut self, result: Result<EngineStats, String>) {
        match result {
            // Not the last word: another restart follows.
            _ if self.restart_wanted => {}
            Ok(stats) => {
                self.snapshot.stats = stats;
                self.info(
                    "Encoder restarted",
                    "FPS, bitrate, codec and GOP are live now.",
                );
            }
            Err(e) => self.error("Could not restart the encoder", &e),
        }
    }

    /// The toast always fires: it is the only feedback while the window is
    /// hidden, and it never takes focus. The window only comes up when that
    /// cannot minimise a game, see [`crate::state::safe_to_raise`].
    fn on_saved(
        &mut self,
        request: SaveRequest,
        clip: ClipWriteResult,
        safe_to_raise: bool,
    ) -> Vec<Effect> {
        let body = match request.game {
            Some(game) => format!("{game} — last {AUTOSAVE_SECONDS:.0} s saved"),
            None => format!(
                "{} · {} · {}",
                clip.file_name,
                format::duration(clip.duration_seconds),
                format::bytes(clip.size_bytes)
            ),
        };
        self.set_status(Tone::Ok, &format!("Saved · {:.0} ms", clip.flush_ms), &body);

        let mut effects = vec![Effect::ToastSaved {
            file_name: clip.file_name,
            duration_seconds: clip.duration_seconds,
            trigger: request.trigger,
        }];
        if self.snapshot.settings.play_save_sound {
            effects.push(Effect::PlaySaveSound);
        }
        if request.raise && safe_to_raise {
            effects.push(Effect::ShowWindow);
        }
        effects
    }

    fn on_save_failed(&mut self, trigger: SaveTrigger, error: SaveError) -> Option<Effect> {
        use SaveError::{Engine, InProgress, Privacy};
        let message = error.to_string();
        match (error, trigger) {
            // The buffer was empty or gone, so there was nothing to save.
            (
                Engine(RecorderError::NotRunning | RecorderError::EmptyBuffer) | InProgress,
                SaveTrigger::Autosave,
            ) => {}
            (_, SaveTrigger::Autosave) => {
                log::warn!("[yascreenclipper] auto-save failed: {message}");
                self.error("Auto-save failed", &message);
            }
            (InProgress, _) => self.warn("Save already running", &message),
            (Privacy(_), _) => {
                // The refusal says what to do about it, so show it as it is.
                self.error("Nothing saved", &message);
                return Some(Effect::ToastProblem(message));
            }
            (Engine(_), _) => self.error("Save failed", &message),
        }
        None
    }

    fn on_update_checked(&mut self, result: Result<UpdateCheck, String>) {
        self.checking_for_updates = false;
        self.snapshot.update_failed = result.is_err();
        self.snapshot.update_status = match result {
            Ok(UpdateCheck::UpToDate) => "Up to date".to_string(),
            Ok(UpdateCheck::Available { version }) => {
                self.info(
                    "Update available",
                    &format!("YAScreenClipper {version} is out — see the Releases page."),
                );
                format!("{version} available")
            }
            Err(e) => format!("Check failed: {e}"),
        };
    }

    pub fn folder_did_not_open(&mut self, error: &str) {
        self.error("Could not open the folder", error);
    }

    // -----------------------------------------------------------------------
    // Hotkeys
    // -----------------------------------------------------------------------

    /// The next key combo or controller button becomes the binding of `action`.
    pub fn begin_hotkey_capture(&mut self, action: HotkeyAction) {
        self.snapshot.recording_hotkey = Some(action);
    }

    pub fn cancel_hotkey_capture(&mut self) {
        self.snapshot.recording_hotkey = None;
    }

    /// Binds what the user pressed. Does nothing unless a capture is running.
    pub fn record_binding(&mut self, accelerator: String) -> Vec<Effect> {
        let Some(action) = self.snapshot.recording_hotkey.take() else {
            return Vec::new();
        };
        if let Err(e) = hotkeys::validate_binding(&accelerator) {
            self.error("Hotkey not accepted", &e);
            return Vec::new();
        }
        let accelerator = Some(accelerator);
        self.change_settings(match action {
            HotkeyAction::Save => SettingsPatch {
                hotkey_save: accelerator,
                ..Default::default()
            },
            HotkeyAction::Toggle => SettingsPatch {
                hotkey_toggle: accelerator,
                ..Default::default()
            },
        })
    }

    /// Whether controller buttons matter right now: one is bound, or could be
    /// the next binding.
    pub fn needs_gamepad(&self) -> bool {
        self.snapshot.recording_hotkey.is_some() || self.hotkeys.uses_gamepad()
    }

    /// A global hotkey fired. `id` is the OS registration.
    pub fn on_hotkey(&mut self, id: u32) -> Vec<Effect> {
        let Some(action) = self.hotkeys.action_for(id) else {
            return Vec::new();
        };
        if self.snapshot.recording_hotkey.is_some() {
            // Windows gives a registered combo to us instead of the window, so
            // this is how pressing one that is already in use arrives.
            let settings = &self.snapshot.settings;
            let accelerator = match action {
                HotkeyAction::Save => settings.hotkey_save.clone(),
                HotkeyAction::Toggle => settings.hotkey_toggle.clone(),
            };
            return self.record_binding(accelerator);
        }
        self.handle(Intent::Hotkey(action))
    }

    /// Either records the button or fires what it is bound to, never both.
    pub fn on_gamepad_button(&mut self, button: GamepadButton) -> Vec<Effect> {
        if self.snapshot.recording_hotkey.is_some() {
            return self.record_binding(button.accelerator());
        }
        match self.hotkeys.action_for_button(button) {
            Some(action) => self.handle(Intent::Hotkey(action)),
            None => Vec::new(),
        }
    }

    // -----------------------------------------------------------------------
    // News from the background loops
    // -----------------------------------------------------------------------

    pub fn on_stats(&mut self, stats: EngineStats) {
        self.snapshot.stats = stats;
    }

    pub fn on_power(&mut self, power: PowerState) {
        self.snapshot.power = Some(power);
    }

    pub fn on_foreground_app(&mut self, app: ForegroundApp) {
        remember_app(&mut self.snapshot.recent_apps, app);
    }

    /// Privacy mode paused or resumed capture because of what has focus.
    pub fn on_privacy_gate(&mut self, paused: bool) {
        if paused {
            self.info(
                "Privacy mode paused",
                "No game is focused — nothing is being recorded.",
            );
        } else {
            self.info("Privacy mode resumed", "Capture is live again.");
        }
    }

    // -----------------------------------------------------------------------
    // Status line
    // -----------------------------------------------------------------------

    /// Something went wrong while starting up. There is only one status line, so
    /// several problems share it.
    pub fn startup_problem(&mut self, title: &'static str, body: String) {
        self.startup_problems.push((title, body));
        let title = match self.startup_problems.as_slice() {
            [(title, _)] => *title,
            _ => "Problems at startup",
        };
        let bodies: Vec<&str> = self.startup_problems.iter().map(|(_, b)| b.as_str()).collect();
        let body = bodies.join(" ");
        self.warn(title, &body);
    }

    pub fn warn(&mut self, title: &str, body: &str) {
        self.set_status(Tone::Warn, title, body);
    }

    fn info(&mut self, title: &str, body: &str) {
        self.set_status(Tone::Info, title, body);
    }

    fn error(&mut self, title: &str, body: &str) {
        self.set_status(Tone::Err, title, body);
    }

    fn set_status(&mut self, tone: Tone, title: &str, body: &str) {
        self.snapshot.status = Some(Status {
            tone,
            title: title.to_string(),
            body: body.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::hotkeys::recorder::Recorder;
    use crate::state::tests::{break_saving, hotkeys, temp_state};

    const EVERY_OPERATION: [Intent; 9] = [
        Intent::Arm,
        Intent::Disarm,
        Intent::ToggleArm,
        Intent::SaveReplay,
        Intent::TraySaveReplay,
        Intent::SaveLast30,
        Intent::TraySaveLast30,
        Intent::Hotkey(HotkeyAction::Save),
        Intent::Hotkey(HotkeyAction::Toggle),
    ];

    fn controller(tag: &str) -> Controller {
        let (state, _dir) = temp_state(&format!("controller-{tag}"));
        Controller::new(Arc::new(state), hotkeys(&Recorder::default()), |_| Ok(()))
    }

    /// A controller whose engine looks armed.
    fn armed(tag: &str) -> Controller {
        let controller = controller(tag);
        controller.state.engine.pretend_running(true);
        controller
    }

    /// The only effect, which must be a job.
    fn job(effects: Vec<Effect>) -> Work {
        match <[Effect; 1]>::try_from(effects) {
            Ok([Effect::Run(job)]) => job.work,
            _ => panic!("expected exactly one job"),
        }
    }

    fn title(controller: &Controller) -> &str {
        controller.snapshot.status.as_ref().map_or("", |s| &s.title)
    }

    fn body(controller: &Controller) -> &str {
        controller.snapshot.status.as_ref().map_or("", |s| &s.body)
    }

    fn bitrate(kbps: u32) -> SettingsPatch {
        SettingsPatch {
            bitrate_kbps: Some(kbps),
            ..Default::default()
        }
    }

    impl Controller {
        fn armed_with(&mut self, at_launch: bool, result: Result<(), &str>) -> Vec<Effect> {
            let result = result.map(|()| self.state.engine_stats()).map_err(String::from);
            self.finish(Done(Outcome::Armed { at_launch, result }))
        }

        fn restarted(&mut self, result: Result<(), &str>) -> Vec<Effect> {
            let result = result.map(|()| self.state.engine_stats()).map_err(String::from);
            self.finish(Done(Outcome::Restarted(result)))
        }

        fn saved(
            &mut self,
            work: Work,
            safe_to_raise: bool,
            result: Result<(), SaveError>,
        ) -> Vec<Effect> {
            let Work::Save(request) = work else {
                panic!("expected a save, got {work:?}");
            };
            let result = result.map(|()| ClipWriteResult {
                path: String::new(),
                file_name: "clip.mp4".into(),
                duration_seconds: 65.0,
                size_bytes: 2 * 1024 * 1024,
                flush_ms: 12.0,
                timing: Default::default(),
                width: 0,
                height: 0,
                fps: 60,
                has_audio: true,
            });
            let stats = self.state.engine_stats();
            self.finish(Done(Outcome::Saved {
                request,
                result,
                safe_to_raise,
                stats,
            }))
        }
    }

    // ------------------------------------------------ one operation at a time

    #[test]
    fn a_second_operation_is_refused_whoever_asks() {
        for first in EVERY_OPERATION {
            let mut c = armed("overlap");
            let _running = job(c.handle(first));
            assert!(c.snapshot.busy);

            for second in EVERY_OPERATION {
                assert!(c.handle(second).is_empty(), "{second:?} during {first:?}");
                assert_eq!(title(&c), "One moment");
            }
            assert!(c.on_hotkey(hotkey_id("Alt+C")).is_empty());
            assert!(c.arm_at_launch().is_empty());
        }
    }

    #[test]
    fn everything_else_still_works_during_an_operation() {
        let mut c = armed("overlap-other");
        let _running = job(c.handle(Intent::SaveReplay));
        assert!(matches!(c.handle(Intent::ShowWindow)[..], [Effect::ShowWindow]));
        assert!(matches!(c.handle(Intent::OpenClipsFolder)[..], [Effect::OpenFolder(_)]));
        assert!(matches!(c.handle(Intent::Quit)[..], [Effect::Quit]));
        assert_eq!(job(c.handle(Intent::CheckForUpdates)), Work::CheckForUpdates);
        assert_eq!(c.snapshot.status, None);
    }

    #[test]
    fn the_next_operation_may_start_once_the_last_one_failed() {
        let mut c = controller("failed");
        assert_eq!(job(c.handle(Intent::Arm)), Work::Arm { at_launch: false });
        assert!(c.armed_with(false, Err("no encoder")).is_empty());
        assert_eq!((title(&c), body(&c)), ("Could not arm the buffer", "no encoder"));
        assert_eq!(job(c.handle(Intent::Arm)), Work::Arm { at_launch: false });
    }

    #[test]
    fn toggling_follows_the_engine_rather_than_the_last_snapshot() {
        let mut c = controller("toggle");
        c.state.engine.pretend_running(true);
        assert_eq!(job(c.handle(Intent::ToggleArm)), Work::Disarm);
        c.state.engine.pretend_running(false);
        let stats = c.state.engine_stats();
        assert!(c.finish(Done(Outcome::Disarmed(stats))).is_empty());
        assert_eq!(job(c.handle(Intent::ToggleArm)), Work::Arm { at_launch: false });
    }

    #[test]
    fn auto_save_gives_way_to_a_running_operation_without_a_word() {
        let mut c = armed("autosave-busy");
        let save = job(c.handle(Intent::SaveReplay));
        assert!(c.autosave("cs2.exe".into()).is_empty());
        assert_eq!(c.snapshot.status, None);
        c.saved(save, false, Ok(()));

        // The other way around, the user asked, so they are told.
        let auto = job(c.autosave("cs2.exe".into()));
        assert!(c.handle(Intent::Hotkey(HotkeyAction::Save)).is_empty());
        assert_eq!(title(&c), "One moment");
        c.saved(auto, true, Ok(()));
        assert_eq!(body(&c), "cs2.exe — last 30 s saved");

        c.state.engine.pretend_running(false);
        assert!(c.autosave("cs2.exe".into()).is_empty());
    }

    #[test]
    fn an_update_check_runs_beside_an_operation_but_only_once() {
        let mut c = armed("update");
        assert_eq!(job(c.handle(Intent::CheckForUpdates)), Work::CheckForUpdates);
        assert!(c.handle(Intent::CheckForUpdates).is_empty());
        assert_eq!(c.snapshot.update_status, "Checking…");

        let _save = job(c.handle(Intent::SaveReplay));
        let result = Ok(UpdateCheck::Available {
            version: "9.0.0".into(),
        });
        assert!(c.finish(Done(Outcome::UpdateChecked(result))).is_empty());
        assert!(c.snapshot.busy, "the save is still running");
        assert_eq!(c.snapshot.update_status, "9.0.0 available");

        job(c.handle(Intent::CheckForUpdates));
        c.finish(Done(Outcome::UpdateChecked(Err("offline".into()))));
        assert_eq!(c.snapshot.update_status, "Check failed: offline");
        assert!(c.snapshot.update_failed);
    }

    // --------------------------------------------------------------- restarts

    #[test]
    fn rapid_encoder_changes_end_in_one_more_restart() {
        let mut c = armed("rapid");
        assert_eq!(job(c.change_settings(bitrate(4_000))), Work::Restart);
        for kbps in [5_000, 6_000, 7_000] {
            assert!(c.change_settings(bitrate(kbps)).is_empty());
        }

        assert_eq!(job(c.restarted(Ok(()))), Work::Restart);
        assert_eq!(body(&c), "Restarting the encoder…", "not finished yet");
        assert!(c.restarted(Ok(())).is_empty());
        assert_eq!(title(&c), "Encoder restarted");
        assert_eq!(c.snapshot.settings.bitrate_kbps, 7_000);
        assert!(!c.snapshot.busy);
    }

    #[test]
    fn a_change_during_another_operation_restarts_after_it() {
        let mut c = armed("restart-after");
        let save = job(c.handle(Intent::SaveReplay));
        assert!(c.change_settings(bitrate(5_000)).is_empty());
        let restart = c.saved(save, false, Ok(())).pop().unwrap();
        assert_eq!(job(vec![restart]), Work::Restart);
        c.restarted(Ok(()));

        // Arming may have read the old settings already.
        c.state.engine.pretend_running(false);
        job(c.handle(Intent::Arm));
        assert!(c.change_settings(bitrate(6_000)).is_empty());
        c.state.engine.pretend_running(true);
        assert_eq!(job(c.armed_with(false, Ok(()))), Work::Restart);
    }

    #[test]
    fn choosing_what_is_already_selected_restarts_nothing() {
        let mut c = armed("unchanged");
        let now = c.snapshot.settings.clone();
        let patches = [
            SettingsPatch {
                target_fps: Some(now.target_fps),
                ..Default::default()
            },
            SettingsPatch {
                codec: Some(now.codec),
                ..Default::default()
            },
            bitrate(now.bitrate_kbps),
            SettingsPatch {
                rate_control: Some(now.rate_control),
                ..Default::default()
            },
            SettingsPatch {
                gop_seconds: Some(now.gop_seconds),
                ..Default::default()
            },
            SettingsPatch {
                quality_level: Some(now.quality_level),
                ..Default::default()
            },
            SettingsPatch {
                monitor_index: Some(now.monitor_index),
                ..Default::default()
            },
            SettingsPatch {
                capture_system_audio: Some(now.capture_system_audio),
                ..Default::default()
            },
            SettingsPatch {
                capture_microphone: Some(now.capture_microphone),
                ..Default::default()
            },
        ];
        for patch in patches {
            let what = format!("{patch:?}");
            assert!(c.change_settings(patch).is_empty(), "{what}");
            assert_eq!(body(&c), "Applied immediately.", "{what}");
            assert!(!c.snapshot.busy, "{what}");
        }
    }

    #[test]
    fn a_live_change_beside_an_unchanged_encoder_setting_restarts_nothing() {
        let mut c = armed("live-beside");
        let patch = SettingsPatch {
            target_fps: Some(c.snapshot.settings.target_fps),
            buffer_seconds: Some(30),
            game_volume: Some(50),
            ..Default::default()
        };
        assert!(c.change_settings(patch).is_empty());
        assert_eq!(body(&c), "Applied immediately.");
        assert_eq!(c.snapshot.settings.buffer_seconds, 30);
    }

    #[test]
    fn an_unchanged_value_during_an_operation_leaves_nothing_to_restart() {
        let mut c = armed("unchanged-busy");
        let save = job(c.handle(Intent::SaveReplay));
        let current = c.snapshot.settings.bitrate_kbps;
        assert!(c.change_settings(bitrate(current)).is_empty());
        assert_eq!(body(&c), "Applied immediately.");
        let effects = c.saved(save, false, Ok(()));
        assert!(!effects.iter().any(|e| matches!(e, Effect::Run(_))));
        assert!(!c.snapshot.busy);
    }

    #[test]
    fn a_settled_bitrate_restarts_the_encoder_once() {
        let mut c = armed("settled");
        // The deck sends one patch for a whole burst of typing or stepping.
        assert_eq!(job(c.change_settings(bitrate(30_000))), Work::Restart);
        assert!(c.restarted(Ok(())).is_empty());
        // Sending the same value again is not another one.
        assert!(c.change_settings(bitrate(30_000)).is_empty());
        assert!(!c.snapshot.busy);
    }

    #[test]
    fn a_stopped_engine_is_not_started_by_a_settings_change() {
        let mut c = controller("stopped");
        assert!(c.change_settings(bitrate(5_000)).is_empty());
        assert_eq!(body(&c), "Applies the next time the buffer is armed.");

        // The same if it stops while the change waits.
        c.state.engine.pretend_running(true);
        assert_eq!(job(c.handle(Intent::Disarm)), Work::Disarm);
        assert!(c.change_settings(bitrate(6_000)).is_empty());
        c.state.engine.pretend_running(false);
        let stats = c.state.engine_stats();
        assert!(c.finish(Done(Outcome::Disarmed(stats))).is_empty());
        assert_eq!(title(&c), "Buffer disarmed");
        // And the wish does not linger until the next operation.
        c.state.engine.pretend_running(true);
        job(c.handle(Intent::Arm));
        assert!(c.armed_with(false, Ok(())).is_empty());
    }

    #[test]
    fn a_failed_restart_is_tried_again_only_for_newer_settings() {
        let mut c = armed("retry");
        job(c.change_settings(bitrate(5_000)));
        assert!(c.change_settings(bitrate(6_000)).is_empty());
        c.state.engine.pretend_running(false);
        assert_eq!(job(c.restarted(Err("no such monitor"))), Work::Restart);
        assert!(c.restarted(Err("no such monitor")).is_empty());
        assert_eq!(title(&c), "Could not restart the encoder");
        assert_eq!(body(&c), "no such monitor");
    }

    #[test]
    fn a_rejected_patch_changes_nothing() {
        let (state, dir) = temp_state("controller-rejected");
        let mut c = Controller::new(
            Arc::new(state),
            hotkeys(&Recorder::default()),
            |_| Ok(()),
        );
        c.state.engine.pretend_running(true);
        let before = c.snapshot.settings.bitrate_kbps;
        break_saving(&dir);
        assert!(c.change_settings(bitrate(before + 1_000)).is_empty());
        assert_eq!(title(&c), "Settings not saved");
        assert_eq!(c.snapshot.settings.bitrate_kbps, before);
        assert!(!c.snapshot.busy);
    }

    #[test]
    fn only_always_on_top_reaches_the_window() {
        let mut c = armed("topmost");
        let patch = SettingsPatch {
            always_on_top: Some(true),
            ..Default::default()
        };
        assert!(matches!(c.change_settings(patch)[..], [Effect::SetTopmost(true)]));
        assert_eq!(body(&c), "Applied immediately.");
    }

    // ----------------------------------------------------------------- launch

    #[test]
    fn arming_at_launch_never_hides_a_startup_problem() {
        let mut c = controller("launch");
        c.startup_problem("Hotkey unavailable", "Alt+C is taken.".into());
        assert_eq!((title(&c), body(&c)), ("Hotkey unavailable", "Alt+C is taken."));

        c.snapshot.settings.autostart_buffer = true;
        assert_eq!(job(c.arm_at_launch()), Work::Arm { at_launch: true });
        c.armed_with(true, Ok(()));
        assert_eq!(title(&c), "Hotkey unavailable");

        // A failure is added to it, and also shown outside of the window, which
        // may be hidden.
        job(c.arm_at_launch());
        let effects = c.armed_with(true, Err("No encoder."));
        assert!(matches!(effects[..], [Effect::ToastProblem(_)]));
        assert_eq!(title(&c), "Problems at startup");
        assert_eq!(body(&c), "Alt+C is taken. No encoder.");
    }

    #[test]
    fn launching_only_arms_if_the_user_wants_it() {
        let mut c = controller("launch-off");
        c.snapshot.settings.autostart_buffer = false;
        assert!(c.arm_at_launch().is_empty());
        assert!(!c.snapshot.busy);
    }

    // ------------------------------------------------------------------ saves

    #[test]
    fn a_save_raises_the_window_only_when_asked_and_safe() {
        for (intent, seconds, trigger, may_raise) in [
            (Intent::SaveReplay, None, SaveTrigger::Ui, false),
            (Intent::SaveLast30, Some(30.0), SaveTrigger::Ui, false),
            (Intent::TraySaveReplay, None, SaveTrigger::Tray, true),
            (Intent::TraySaveLast30, Some(30.0), SaveTrigger::Tray, false),
            (Intent::Hotkey(HotkeyAction::Save), None, SaveTrigger::Hotkey, true),
        ] {
            for safe in [false, true] {
                let mut c = armed("raise");
                let work = job(c.handle(intent));
                let Work::Save(request) = &work else {
                    panic!("{intent:?} did not save");
                };
                assert_eq!((request.max_seconds, request.trigger), (seconds, trigger));

                let effects = c.saved(work, safe, Ok(()));
                assert!(matches!(effects[0], Effect::ToastSaved { .. }), "{intent:?}");
                let raised = effects.iter().any(|e| matches!(e, Effect::ShowWindow));
                assert_eq!(raised, may_raise && safe, "{intent:?}");
                assert_eq!(title(&c), "Saved · 12 ms");
                assert_eq!(body(&c), "clip.mp4 · 1:05 · 2.0 MB");
            }
        }
    }

    #[test]
    fn the_save_sound_follows_its_setting() {
        for wanted in [true, false] {
            let mut c = armed("sound");
            c.snapshot.settings.play_save_sound = wanted;
            let work = job(c.handle(Intent::SaveReplay));
            let effects = c.saved(work, false, Ok(()));
            let played = effects.iter().any(|e| matches!(e, Effect::PlaySaveSound));
            assert_eq!(played, wanted);
        }
    }

    #[test]
    fn a_failed_save_says_what_happened() {
        let engine = |e| SaveError::Engine(e);
        let disk_full = || engine(RecorderError::Io("disk full".into()));
        let privacy = || SaveError::Privacy("Privacy mode: focus a game.".into());
        let auto = || armed("save-failed").autosave("cs2.exe".into());
        let user = || armed("save-failed").handle(Intent::SaveReplay);

        // (request, error, title, body, toast)
        let cases = [
            (user(), disk_full(), "Save failed", "io error: disk full", false),
            (user(), privacy(), "Nothing saved", "Privacy mode: focus a game.", true),
            (
                user(),
                SaveError::InProgress,
                "Save already running",
                "Save replay already in progress",
                false,
            ),
            (auto(), engine(RecorderError::EmptyBuffer), "", "", false),
            (auto(), engine(RecorderError::NotRunning), "", "", false),
            (auto(), disk_full(), "Auto-save failed", "io error: disk full", false),
        ];
        for (request, error, expected_title, expected_body, toast) in cases {
            let mut c = armed("save-failed");
            let what = format!("{error:?}");
            let effects = c.saved(job(request), true, Err(error));
            assert_eq!((title(&c), body(&c)), (expected_title, expected_body), "{what}");
            assert_eq!(
                matches!(effects[..], [Effect::ToastProblem(_)]),
                toast,
                "{what}"
            );
            assert_eq!(effects.len(), toast as usize, "{what}");
        }
    }

    #[test]
    fn a_job_runs_on_any_thread() {
        // Nothing is armed, so the save fails before it reaches the GPU.
        let mut c = controller("thread");
        let Some(Effect::Run(job)) = c.handle(Intent::SaveReplay).pop() else {
            panic!("expected a job");
        };
        let done = std::thread::spawn(move || job.run()).join().unwrap();
        c.finish(done);
        assert_eq!(title(&c), "Save failed");
        assert!(!c.snapshot.busy);
    }

    // ---------------------------------------------------------------- hotkeys

    fn hotkey_id(combo: &str) -> u32 {
        combo.parse::<global_hotkey::hotkey::HotKey>().unwrap().id()
    }

    fn work_of(effects: Vec<Effect>) -> Option<Work> {
        (!effects.is_empty()).then(|| job(effects))
    }

    #[test]
    fn a_recorded_combo_replaces_the_binding() {
        let mut c = armed("record");
        c.begin_hotkey_capture(HotkeyAction::Save);
        assert!(c.record_binding("Ctrl+Alt+F9".into()).is_empty());
        assert_eq!(c.snapshot.recording_hotkey, None);
        assert_eq!(c.snapshot.settings.hotkey_save, "Ctrl+Alt+F9");
        assert!(c.on_hotkey(hotkey_id("Alt+C")).is_empty(), "released");
        assert!(matches!(
            work_of(c.on_hotkey(hotkey_id("Ctrl+Alt+F9"))),
            Some(Work::Save(_))
        ));
    }

    #[test]
    fn a_press_while_recording_is_never_also_fired() {
        let mut c = armed("record-fire");
        // Its own combo: stays as it is.
        c.begin_hotkey_capture(HotkeyAction::Save);
        assert!(c.on_hotkey(hotkey_id("Alt+C")).is_empty());
        assert_eq!(c.snapshot.recording_hotkey, None);
        assert_eq!(c.snapshot.settings.hotkey_save, "Alt+C");
        assert_eq!(title(&c), "Settings saved");

        // The combo of the other action: refused, like any other conflict.
        c.begin_hotkey_capture(HotkeyAction::Toggle);
        assert!(c.on_hotkey(hotkey_id("Alt+C")).is_empty());
        assert_eq!(title(&c), "Settings not saved");
        assert_eq!(c.snapshot.settings.hotkey_toggle, "Alt+Shift+C");

        // A controller button binds first and fires from then on.
        c.begin_hotkey_capture(HotkeyAction::Save);
        assert!(c.on_gamepad_button(GamepadButton::SOUTH).is_empty());
        assert!(matches!(
            work_of(c.on_gamepad_button(GamepadButton::SOUTH)),
            Some(Work::Save(_))
        ));
    }

    #[test]
    fn controllers_are_only_polled_while_one_can_matter() {
        let mut c = controller("gamepad");
        assert!(!c.needs_gamepad());
        c.begin_hotkey_capture(HotkeyAction::Save);
        assert!(c.needs_gamepad(), "the next press may be a button");
        c.cancel_hotkey_capture();
        assert!(!c.needs_gamepad());

        c.begin_hotkey_capture(HotkeyAction::Toggle);
        c.on_gamepad_button(GamepadButton::START);
        assert!(c.needs_gamepad(), "bound to a button now");
        c.begin_hotkey_capture(HotkeyAction::Toggle);
        c.record_binding("Alt+Shift+C".into());
        assert!(!c.needs_gamepad());
    }

    #[test]
    fn a_combo_windows_cannot_use_ends_the_recording_with_a_reason() {
        let mut c = controller("record-bad");
        c.begin_hotkey_capture(HotkeyAction::Save);
        assert!(c.record_binding("C".into()).is_empty());
        assert_eq!(title(&c), "Hotkey not accepted");
        assert_eq!(c.snapshot.recording_hotkey, None);

        c.begin_hotkey_capture(HotkeyAction::Save);
        c.cancel_hotkey_capture();
        assert!(c.record_binding("Ctrl+Alt+F9".into()).is_empty());
        assert_eq!(c.snapshot.settings.hotkey_save, "Alt+C");
    }
}

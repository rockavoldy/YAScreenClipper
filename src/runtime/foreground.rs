//! The 2 s foreground poll: privacy gate + auto-save-on-game-exit.
//!
//! Port of the `useEffect` in `App.tsx:520`, minus profile auto-switching
//! (deferred with the profiles UI) and auto-save-on-exit kept intact because it
//! is a shipping feature.
//!
//! Ordering inside one tick is load-bearing and preserved:
//!
//! 1. **Auto-save first**. The flush carries the exe of the game that just lost
//!    focus, so the clip lands in the right per-game folder.
//! 2. **Privacy gate second**, so the last 30 s of a closed game are flushed
//!    *before* the gate drops the ring history.
//!
//! Two thresholds are user-visible contracts from the original: a game must
//! have held focus for at least [`FOCUS_MIN_MS`] before its exit auto-saves,
//! and two auto-saves are at least [`AUTOSAVE_COOLDOWN_MS`] apart.

use std::time::Duration;

use gpui_kit::{AppContext as _, WeakEntity};

use crate::foreground::ForegroundApp;
use crate::policy::game::{classify, AppKind};
use crate::policy::privacy::{PrivacyGateHysteresis, DEFAULT_WINDOW_MS};
use crate::settings::Settings;
use crate::state::{AppState, SaveTrigger};
use crate::ui::deck::Deck;

/// How often the foreground is sampled.
pub const POLL: Duration = Duration::from_millis(2_000);
/// A game must have held focus this long before its exit triggers an autosave.
pub const FOCUS_MIN_MS: u64 = 10_000;
/// Minimum gap between two auto-saves.
pub const AUTOSAVE_COOLDOWN_MS: u64 = 60_000;
/// Auto-saves flush this much of the ring.
pub const AUTOSAVE_SECONDS: f32 = 30.0;

/// How long a failed foreground query may last before the game counts as gone.
/// Windows often reports no window at all while a fullscreen game closes, which
/// is exactly when auto-save matters.
pub const MAX_GAP_MS: u64 = 5_000;

/// The app that had focus at the last successful query.
#[derive(Debug, Clone)]
struct Focus {
    exe: String,
    since_ms: u64,
    last_seen_ms: u64,
    /// Whether it counted as a game at any point. A game often leaves
    /// fullscreen just before it closes.
    was_game: bool,
}

/// Mutable state owned by the loop. Split out from the view so the whole policy
/// is testable without a window.
#[derive(Debug)]
pub struct ForegroundWatcher {
    pub gate: PrivacyGateHysteresis,
    focus: Option<Focus>,
    /// `None` until the first autosave: the cooldown must not suppress the
    /// very first one just because the clock started at zero.
    last_autosave_ms: Option<u64>,
}

impl ForegroundWatcher {
    pub fn new() -> Self {
        Self {
            gate: PrivacyGateHysteresis::new(DEFAULT_WINDOW_MS),
            focus: None,
            last_autosave_ms: None,
        }
    }

    /// What one poll decided to do. Returned instead of performed so the
    /// decision can be asserted in tests.
    pub fn observe(
        &mut self,
        app: Option<&ForegroundApp>,
        settings: &Settings,
        now_ms: u64,
    ) -> Decision {
        let kind = classify(app, &settings.game_overrides);
        // Auto-save first: it carries the exe of the game that just lost focus.
        let autosave = app
            .and_then(|app| self.focus_moved(&app.exe, kind, now_ms))
            .filter(|_| settings.autosave_on_game_exit && self.autosave_is_due(now_ms));
        if autosave.is_some() {
            self.last_autosave_ms = Some(now_ms);
        }

        // Only meaningful while privacy mode is on; `tick` un-gates instantly
        // and one-shot when it is off.
        let gate = self.gate.tick(
            settings.privacy_pause_when_unfocused,
            kind.pauses_privacy_mode(),
            now_ms,
        );
        Decision { gate, autosave }
    }

    /// Records who has focus. Returns the game that just lost it, if it had
    /// been focused for long enough.
    fn focus_moved(&mut self, exe: &str, kind: AppKind, now_ms: u64) -> Option<String> {
        let recent = |f: &Focus| now_ms.saturating_sub(f.last_seen_ms) <= MAX_GAP_MS;
        if let Some(focus) = self.focus.as_mut().filter(|f| f.exe == exe && recent(f)) {
            focus.last_seen_ms = now_ms;
            focus.was_game |= kind.is_game();
            return None;
        }
        let left = self.focus.replace(Focus {
            exe: exe.to_string(),
            since_ms: now_ms,
            last_seen_ms: now_ms,
            was_game: kind.is_game(),
        })?;
        (left.exe != exe
            && left.was_game
            && recent(&left)
            && now_ms.saturating_sub(left.since_ms) >= FOCUS_MIN_MS)
            .then_some(left.exe)
    }

    fn autosave_is_due(&self, now_ms: u64) -> bool {
        self.last_autosave_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= AUTOSAVE_COOLDOWN_MS)
    }

    /// Commits a gate value the engine accepted. Must not be called on failure:
    /// the next tick then retries the apply.
    pub fn commit_gate(&mut self, gate: bool) {
        self.gate.commit(gate);
    }
}

impl Default for ForegroundWatcher {
    fn default() -> Self {
        Self::new()
    }
}

/// What one poll wants done. Empty means "nothing changed".
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Gate value to push to the engine, if it changed.
    pub gate: Option<bool>,
    /// The exe that just lost focus, if an autosave is due.
    pub autosave: Option<String>,
}

/// Starts the poll. Blocking foreground queries happen on the background
/// executor.
pub fn start(deck: WeakEntity<Deck>, state: std::sync::Arc<AppState>, cx: &mut gpui_kit::App) {
    cx.spawn(async move |cx| {
        let mut watcher = ForegroundWatcher::new();
        let started = std::time::Instant::now();

        loop {
            let state_bg = std::sync::Arc::clone(&state);
            let sample = cx
                .background_spawn(async move {
                    (
                        crate::foreground::foreground_app(),
                        state_bg.settings_snapshot(),
                        state_bg.is_privacy_gated(),
                    )
                })
                .await;

            let (app, settings, gated) = sample;
            watcher.gate.sync(gated);
            let now_ms = started.elapsed().as_millis() as u64;
            let decision = watcher.observe(app.as_ref(), &settings, now_ms);

            // Offer the app on the settings page, where the user can correct
            // what it was taken for.
            if let Some(app) = app {
                deck.update(cx, |deck, _cx| deck.on_foreground_app(app)).ok();
            }

            // --- autosave (blocking flush, so off the UI thread) -----------
            if let Some(previous_exe) = decision.autosave {
                let state_bg = std::sync::Arc::clone(&state);
                let saved = cx
                    .background_spawn(async move {
                        state_bg
                            .save_instant_replay(
                                Some(AUTOSAVE_SECONDS),
                                SaveTrigger::Autosave,
                                Some(previous_exe.clone()),
                            )
                            .map(|outcome| (outcome, previous_exe))
                    })
                    .await;

                if let Ok((outcome, exe)) = saved {
                        deck.update(cx, |deck, cx| {
                            // The deck is usually hidden while a game exits, so
                            // the native toast is the only feedback the user
                            // gets.
                            crate::platform::notify::clip_saved(
                                &outcome.clip.file_name,
                                outcome.clip.duration_seconds,
                                SaveTrigger::Autosave.as_str(),
                            );
                            deck.on_clip_saved(outcome, format!("{exe} — last 30 s saved"));
                            cx.notify();
                        })
                        .ok();
                }
                // `Err`: buffer not armed (or privacy refused) — nothing to save.
            }

            // --- privacy gate ---------------------------------------------
            if let Some(gate) = decision.gate {
                let state_bg = std::sync::Arc::clone(&state);
                cx.background_spawn(async move { state_bg.set_privacy_gate(gate) })
                    .await;
                watcher.commit_gate(gate);

                // Only announce transitions that the user caused by toggling
                // privacy mode or by alt-tabbing away. The one-shot un-gate that
                // runs when privacy is switched *off* is silent: the settings
                // row already says it.
                if settings.privacy_pause_when_unfocused {
                    let (title, body) = if gate {
                        ("Privacy mode paused", "No game is focused — nothing is being recorded.")
                    } else {
                        ("Privacy mode resumed", "Capture is live again.")
                    };
                    deck.update(cx, |deck, cx| {
                        deck.status_info(title, body);
                        cx.notify();
                    })
                    .ok();
                }
            }

            cx.background_executor().timer(POLL).await;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::GameOverride;

    /// The gate needs to have been stable for its 5 s window before it fires,
    /// which makes these tests talk in seconds.
    const S: u64 = 1_000;

    const CS2: Option<(&str, Option<bool>)> = Some(("cs2.exe", Some(true)));
    const ELDEN: Option<(&str, Option<bool>)> = Some(("elden.exe", Some(true)));
    const DESKTOP: Option<(&str, Option<bool>)> = Some(("explorer.exe", Some(true)));
    const BROWSER: Option<(&str, Option<bool>)> = Some(("chrome.exe", Some(false)));
    /// Windows gave no answer.
    const FAILED: Option<(&str, Option<bool>)> = None;

    /// A watcher together with the settings it runs under.
    struct Run {
        watcher: ForegroundWatcher,
        settings: Settings,
    }

    impl Run {
        fn new(privacy: bool, autosave: bool) -> Self {
            Self {
                watcher: ForegroundWatcher::new(),
                settings: Settings {
                    privacy_pause_when_unfocused: privacy,
                    autosave_on_game_exit: autosave,
                    ..Settings::default()
                },
            }
        }

        fn see(&mut self, app: Option<(&str, Option<bool>)>, now_ms: u64) -> Decision {
            let app = app.map(|(exe, fills_monitor)| ForegroundApp {
                exe: exe.into(),
                fills_monitor,
            });
            self.watcher.observe(app.as_ref(), &self.settings, now_ms)
        }

        /// Polls every 2 s like the loop does, from `from_s` to `to_s`
        /// inclusive, and returns the last decision.
        fn hold(
            &mut self,
            app: Option<(&str, Option<bool>)>,
            from_s: u64,
            to_s: u64,
        ) -> Decision {
            let mut last = Decision::default();
            for t in (from_s..=to_s).step_by(2) {
                last = self.see(app, t * S);
            }
            last
        }
    }

    // ------------------------------------------------------- auto-save

    #[test]
    fn a_game_that_held_focus_for_long_enough_autosaves_on_exit() {
        let mut run = Run::new(false, true);
        assert_eq!(run.hold(CS2, 0, 20).autosave, None);
        // Desktop takes focus: the *game* is what gets tagged.
        assert_eq!(run.see(DESKTOP, 22 * S).autosave.as_deref(), Some("cs2.exe"));
    }

    #[test]
    fn leaving_an_app_that_is_not_a_game_never_autosaves() {
        for app in [BROWSER, Some(("mytool.exe", Some(false))), DESKTOP] {
            let mut run = Run::new(false, true);
            run.hold(app, 0, 60);
            assert_eq!(run.see(CS2, 62 * S).autosave, None, "{app:?}");
        }
    }

    #[test]
    fn a_quick_alt_tab_does_not_autosave() {
        let mut run = Run::new(false, true);
        run.hold(CS2, 0, 2);
        // Only 4 s of focus: below FOCUS_MIN_MS.
        assert_eq!(run.see(DESKTOP, 4 * S).autosave, None);
    }

    #[test]
    fn the_cooldown_prevents_back_to_back_autosaves() {
        let mut run = Run::new(false, true);
        run.hold(CS2, 0, 18);
        assert_eq!(run.see(DESKTOP, 20 * S).autosave.as_deref(), Some("cs2.exe"));

        // Another game, out again inside the 60 s cooldown: nothing fires.
        run.hold(ELDEN, 22, 38);
        assert_eq!(run.see(DESKTOP, 40 * S).autosave, None);

        // Past the cooldown, the next exit does fire.
        run.hold(ELDEN, 50, 88);
        assert_eq!(run.see(DESKTOP, 90 * S).autosave.as_deref(), Some("elden.exe"));
    }

    #[test]
    fn autosave_respects_the_setting() {
        let mut run = Run::new(false, false);
        run.hold(CS2, 0, 28);
        assert_eq!(run.see(DESKTOP, 30 * S).autosave, None);
    }

    #[test]
    fn a_failed_query_is_not_an_exit_but_does_not_hide_one_either() {
        // Fails for a moment while the game closes.
        let mut run = Run::new(false, true);
        run.hold(CS2, 0, 20);
        assert_eq!(run.see(FAILED, 22 * S).autosave, None);
        assert_eq!(run.see(DESKTOP, 24 * S).autosave.as_deref(), Some("cs2.exe"));

        // Fails for a moment mid-game: the game keeps its time in focus.
        let mut run = Run::new(false, true);
        run.hold(CS2, 0, 8);
        run.see(FAILED, 10 * S);
        run.see(CS2, 12 * S);
        assert_eq!(run.see(DESKTOP, 14 * S).autosave.as_deref(), Some("cs2.exe"));

        // Fails for a minute (locked screen): the last 30 s are no gameplay.
        let mut run = Run::new(false, true);
        run.hold(CS2, 0, 20);
        run.hold(FAILED, 22, 80);
        assert_eq!(run.see(DESKTOP, 82 * S).autosave, None);
    }

    #[test]
    fn a_game_that_leaves_fullscreen_before_closing_still_autosaves() {
        let mut run = Run::new(false, true);
        run.hold(CS2, 0, 20);
        run.see(Some(("cs2.exe", Some(false))), 22 * S);
        assert_eq!(run.see(DESKTOP, 24 * S).autosave.as_deref(), Some("cs2.exe"));
    }

    #[test]
    fn the_very_first_poll_never_autosaves() {
        // There is no "previous" game to tag, and flushing on launch would
        // save whatever the desktop was doing.
        let mut run = Run::new(false, true);
        assert_eq!(run.see(DESKTOP, 100 * S).autosave, None);
    }

    // ------------------------------------------------------- privacy gate

    #[test]
    fn the_privacy_gate_and_autosave_are_evaluated_in_the_right_order() {
        let mut run = Run::new(true, true);
        run.hold(CS2, 0, 20);
        run.watcher.commit_gate(false);
        // Exit to desktop: the autosave must be reported in the SAME decision
        // that also starts the privacy gate countdown, so the caller flushes
        // before dropping the ring.
        let d = run.see(DESKTOP, 22 * S);
        assert_eq!(d.autosave.as_deref(), Some("cs2.exe"));
        // Gate is not applied yet (5 s hysteresis), which is what protects the
        // flush above.
        assert_eq!(d.gate, None);
    }

    #[test]
    fn the_gate_closes_for_the_desktop_and_other_apps_after_its_window() {
        for app in [DESKTOP, BROWSER, Some(("mytool.exe", Some(false)))] {
            let mut run = Run::new(true, false);
            run.see(app, 0);
            assert_eq!(run.see(app, 4 * S).gate, None, "{app:?}");
            assert_eq!(run.see(app, 5 * S).gate, Some(true), "{app:?}");
        }
    }

    #[test]
    fn the_gate_stays_open_for_games_and_failed_queries() {
        // `FAILED` = protected process / lock screen.
        for app in [CS2, Some(("cs2.exe", None)), FAILED] {
            let mut run = Run::new(true, false);
            run.see(app, 0);
            assert_eq!(run.see(app, 10 * S).gate, Some(false), "{app:?}");
        }
    }

    #[test]
    fn marking_an_app_as_a_game_opens_the_gate() {
        let app = Some(("mygame.exe", Some(false)));
        let mut run = Run::new(true, false);
        run.see(app, 0);
        assert_eq!(run.see(app, 6 * S).gate, Some(true));
        run.watcher.commit_gate(true);

        run.settings.game_overrides.push(GameOverride {
            exe_name: "mygame.exe".into(),
            is_game: true,
        });
        run.see(app, 8 * S);
        assert_eq!(run.see(app, 14 * S).gate, Some(false));
    }

    #[test]
    fn disabling_privacy_ungates_immediately() {
        let mut run = Run::new(true, false);
        run.see(DESKTOP, 0);
        assert_eq!(run.see(DESKTOP, 5 * S).gate, Some(true));
        run.watcher.commit_gate(true);
        // Off: one-shot un-gate, no window.
        run.settings.privacy_pause_when_unfocused = false;
        assert_eq!(run.see(DESKTOP, 6 * S).gate, Some(false));
    }
}

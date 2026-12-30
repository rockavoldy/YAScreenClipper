//! Adaptive capture (ECO) loop.
//!
//! Polls the battery/RAM snapshot every 5 s, always — so a future telemetry row
//! stays live even while ECO is off. Once the ECO state has been stable for a
//! few seconds, this loop reports it to [`AppState::set_eco_active`]. What that
//! means for the buffer is decided there, not here, so re-arming or editing
//! settings while ECO is active cannot undo it.
//!
//! Deferred with the STATS view: the threshold *controls* are not exposed in
//! phase 1, but the setting values are still read, so enabling adaptive ECO
//! from `settings.json` works.

use std::time::Duration;

use gpui_kit::{AppContext as _, WeakEntity};

use crate::policy::eco::{DEFAULT_WINDOW_MS, EcoHysteresis, EcoInput, decide_eco};
use crate::power::PowerState;
use crate::state::AppState;
use crate::ui::deck::Deck;

/// 5 s, matching the old `useEffect` poll.
pub const POLL: Duration = Duration::from_secs(5);

/// Loop state, split from the view so the policy stays testable.
#[derive(Debug)]
pub struct EcoRun {
    hysteresis: EcoHysteresis,
}

impl EcoRun {
    pub fn new() -> Self {
        Self {
            hysteresis: EcoHysteresis::new(DEFAULT_WINDOW_MS),
        }
    }

    /// One poll. Returns whether ECO should be active, if that changed.
    ///
    /// Turning ECO off takes effect immediately, and forgets the history so
    /// that turning it on again starts a fresh window.
    pub fn observe(
        &mut self,
        power: &PowerState,
        settings: &crate::settings::Settings,
        now_ms: u64,
    ) -> Option<bool> {
        let input = EcoInput::from_settings(settings);
        if !input.adaptive_eco {
            return self.hysteresis.reset().then_some(false);
        }
        let active = self
            .hysteresis
            .tick(decide_eco(power, &input).active, now_ms)?;
        self.hysteresis.commit(active);
        Some(active)
    }
}

impl Default for EcoRun {
    fn default() -> Self {
        Self::new()
    }
}

/// Starts the loop. `reading_power` is a function pointer rather than a call so
/// the UI never depends on the Windows power module directly.
pub fn start(
    deck: WeakEntity<Deck>,
    state: std::sync::Arc<AppState>,
    cx: &mut gpui_kit::App,
) {
    cx.spawn(async move |cx| {
        let mut run = EcoRun::new();
        let started = std::time::Instant::now();

        loop {
            let state_bg = std::sync::Arc::clone(&state);
            let sample = cx
                .background_spawn(async move {
                    let power = crate::power::read_power_state().ok();
                    let settings = state_bg.settings_snapshot();
                    (power, settings)
                })
                .await;

            let (power, settings) = sample;
            // Telemetry is unavailable this tick — try again next poll.
            if let Some(power) = power {
                let now_ms = started.elapsed().as_millis() as u64;
                if let Some(active) = run.observe(&power, &settings, now_ms) {
                    state.set_eco_active(active);
                }
                // Show the telemetry even when nothing changed.
                deck.update(cx, |deck, cx| {
                    deck.on_power_snapshot(power);
                    cx.notify();
                })
                .ok();
            }

            cx.background_executor().timer(POLL).await;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000;
    const GIB: u64 = 1024 * 1024 * 1024;

    fn settings(adaptive_eco: bool) -> crate::settings::Settings {
        crate::settings::Settings {
            adaptive_eco,
            eco_battery_threshold_pct: 30,
            eco_ram_free_gbs: 4,
            ..crate::settings::Settings::default()
        }
    }

    fn power(on_battery: bool, pct: u8, free_gibs: u64) -> PowerState {
        PowerState {
            on_battery,
            battery_percent: pct,
            available_ram_bytes: free_gibs * GIB,
            total_ram_bytes: 16 * GIB,
        }
    }

    /// A run where ECO has just become active, at `DEFAULT_WINDOW_MS`.
    fn active_run() -> EcoRun {
        let mut run = EcoRun::new();
        let low = power(true, 10, 16);
        assert_eq!(run.observe(&low, &settings(true), 0), None);
        assert_eq!(
            run.observe(&low, &settings(true), DEFAULT_WINDOW_MS),
            Some(true)
        );
        run
    }

    #[test]
    fn eco_off_never_reports_anything() {
        let mut run = EcoRun::new();
        for t in 0..10 {
            assert_eq!(
                run.observe(&power(true, 5, 1), &settings(false), t * S),
                None
            );
        }
    }

    #[test]
    fn activating_waits_for_the_hysteresis_window_and_reports_once() {
        let mut run = EcoRun::new();
        let s = settings(true);
        let low = power(true, 10, 16);
        assert_eq!(run.observe(&low, &s, 0), None);
        assert_eq!(run.observe(&low, &s, DEFAULT_WINDOW_MS - 1), None);
        assert_eq!(run.observe(&low, &s, DEFAULT_WINDOW_MS), Some(true));
        assert_eq!(run.observe(&low, &s, DEFAULT_WINDOW_MS + 5 * S), None);
    }

    #[test]
    fn a_cleared_condition_deactivates_after_the_window() {
        let mut run = active_run();
        let healthy = power(false, 100, 16);
        let t = DEFAULT_WINDOW_MS + 1;
        assert_eq!(run.observe(&healthy, &settings(true), t), None);
        assert_eq!(
            run.observe(&healthy, &settings(true), t + DEFAULT_WINDOW_MS),
            Some(false)
        );
    }

    #[test]
    fn disabling_eco_deactivates_immediately_and_only_once() {
        let mut run = active_run();
        let low = power(true, 10, 16);
        // No hysteresis on the way out.
        let t = DEFAULT_WINDOW_MS + S;
        assert_eq!(run.observe(&low, &settings(false), t), Some(false));
        assert_eq!(run.observe(&low, &settings(false), t + S), None);
    }

    #[test]
    fn eco_works_again_after_being_switched_off_and_on() {
        let mut run = active_run();
        let low = power(true, 10, 16);
        let t = DEFAULT_WINDOW_MS + S;
        run.observe(&low, &settings(false), t);
        assert_eq!(run.observe(&low, &settings(true), t + S), None);
        assert_eq!(
            run.observe(&low, &settings(true), t + S + DEFAULT_WINDOW_MS),
            Some(true)
        );
    }
}

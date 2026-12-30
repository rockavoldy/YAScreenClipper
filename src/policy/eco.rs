//! Adaptive capture (ECO) policy — pure and unit-testable.
//!
//! The deck polls the power snapshot every few seconds and runs [`decide_eco`]
//! over it. When the machine is on battery at/below the configured threshold,
//! or free RAM drops under the threshold, the rolling buffer shrinks to
//! [`ECO_BUFFER_SECONDS`]. When conditions clear, the configured length returns.
//!
//! [`effective_config`] is the only place that turns settings plus ECO into
//! what the engine should be running. Nothing else may decide a buffer length.
//!
//! [`EcoHysteresis`] mirrors [`super::privacy::PrivacyGateHysteresis`]: the
//! desired state must hold for the window before it flips, so a momentary RAM
//! blip never churns the buffer or spams toasts.

use crate::media::recorder::RecorderConfig;
use crate::power::PowerState;
use crate::settings::Settings;

/// Ring length used while ECO is active.
pub const ECO_BUFFER_SECONDS: u32 = 30;
/// Default stability window: 6 s, matching `ECO_HYSTERESIS_MS` in `App.tsx`.
pub const DEFAULT_WINDOW_MS: u64 = 6_000;

const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcoReason {
    Battery,
    Ram,
    Off,
}

impl EcoReason {
    pub fn as_str(self) -> &'static str {
        match self {
            EcoReason::Battery => "battery",
            EcoReason::Ram => "ram",
            EcoReason::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcoDecision {
    pub active: bool,
    pub reason: EcoReason,
}

/// The engine configuration for these settings. `eco_active` only counts while
/// the user has adaptive capture on, so turning it off restores the full buffer
/// at once.
pub fn effective_config(settings: &Settings, eco_active: bool) -> RecorderConfig {
    let mut cfg = settings.to_recorder_config();
    if eco_active && settings.adaptive_eco {
        // Never *raise* the buffer: if the user configured 15 s, ECO keeps 15.
        cfg.buffer_seconds = cfg.buffer_seconds.min(ECO_BUFFER_SECONDS);
    }
    cfg
}

/// The subset of settings the ECO decision reads.
#[derive(Debug, Clone, Copy)]
pub struct EcoInput {
    pub adaptive_eco: bool,
    pub eco_battery_threshold_pct: u32,
    pub eco_ram_free_gbs: u32,
}

impl EcoInput {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            adaptive_eco: s.adaptive_eco,
            eco_battery_threshold_pct: s.eco_battery_threshold_pct,
            eco_ram_free_gbs: s.eco_ram_free_gbs,
        }
    }
}

pub fn decide_eco(power: &PowerState, settings: &EcoInput) -> EcoDecision {
    if !settings.adaptive_eco {
        return EcoDecision {
            active: false,
            reason: EcoReason::Off,
        };
    }

    let low_battery =
        power.on_battery && u32::from(power.battery_percent) <= settings.eco_battery_threshold_pct;
    let low_ram = power.available_ram_bytes < settings.eco_ram_free_gbs as u64 * BYTES_PER_GIB;
    let active = low_battery || low_ram;

    EcoDecision {
        active,
        // Battery wins the label when both fire: it is the more actionable
        // signal for the user.
        reason: if low_battery {
            EcoReason::Battery
        } else if low_ram {
            EcoReason::Ram
        } else {
            EcoReason::Off
        },
    }
}

/// Stability gate for the ECO *active* boolean. The buffer only changes once
/// the desired state has held for the whole window — in either direction, so a
/// RAM blip cannot shrink the buffer for a few seconds and restore it again.
#[derive(Debug, Clone)]
pub struct EcoHysteresis {
    window_ms: u64,
    last_desired: Option<bool>,
    applied: Option<bool>,
    stable_since: u64,
}

impl EcoHysteresis {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            last_desired: None,
            applied: None,
            stable_since: 0,
        }
    }

    /// Feed one poll. Returns the desired state to apply, or `None` for no
    /// change.
    pub fn tick(&mut self, desired: bool, now_ms: u64) -> Option<bool> {
        if self.last_desired != Some(desired) {
            self.last_desired = Some(desired);
            self.stable_since = now_ms;
        }
        if now_ms.saturating_sub(self.stable_since) >= self.window_ms
            && self.applied != Some(desired)
        {
            return Some(desired);
        }
        None
    }

    /// Forgets everything. Returns whether ECO was active.
    pub fn reset(&mut self) -> bool {
        let was_active = self.is_active();
        *self = Self::new(self.window_ms);
        was_active
    }

    /// Call after the engine apply for the value `tick()` returned succeeded.
    pub fn commit(&mut self, value: bool) {
        self.applied = Some(value);
    }

    pub fn is_active(&self) -> bool {
        self.applied == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn power(on_battery: bool, battery_percent: u8, available_gib: u64) -> PowerState {
        PowerState {
            on_battery,
            battery_percent,
            available_ram_bytes: available_gib * BYTES_PER_GIB,
            total_ram_bytes: 16 * BYTES_PER_GIB,
        }
    }

    fn input(adaptive_eco: bool) -> EcoInput {
        EcoInput {
            adaptive_eco,
            eco_battery_threshold_pct: 30,
            eco_ram_free_gbs: 4,
        }
    }

    #[test]
    fn eco_off_is_never_active() {
        let d = decide_eco(&power(true, 5, 1), &input(false));
        assert!(!d.active);
        assert_eq!(d.reason, EcoReason::Off);
    }

    #[test]
    fn on_ac_with_plenty_of_ram_is_not_active() {
        let d = decide_eco(&power(false, 100, 16), &input(true));
        assert!(!d.active);
        assert_eq!(d.reason, EcoReason::Off);
    }

    #[test]
    fn low_battery_activates_eco() {
        let d = decide_eco(&power(true, 20, 16), &input(true));
        assert!(d.active);
        assert_eq!(d.reason, EcoReason::Battery);
    }

    #[test]
    fn battery_exactly_at_the_threshold_activates() {
        // `<=`, not `<`: this is the documented behaviour and easy to flip by
        // accident.
        let d = decide_eco(&power(true, 30, 16), &input(true));
        assert!(d.active);
        assert_eq!(d.reason, EcoReason::Battery);
    }

    #[test]
    fn battery_on_ac_never_activates_from_the_battery_rule() {
        // A low percentage while charging (or an unknown value reported as 0
        // on AC) must not shrink the buffer.
        let d = decide_eco(&power(false, 5, 16), &input(true));
        assert!(!d.active);
    }

    #[test]
    fn low_ram_activates_eco_without_battery_pressure() {
        let d = decide_eco(&power(false, 100, 3), &input(true));
        assert!(d.active);
        assert_eq!(d.reason, EcoReason::Ram);
    }

    #[test]
    fn ram_exactly_at_the_threshold_is_enough() {
        // `available < threshold` is false at equality.
        let d = decide_eco(&power(false, 100, 4), &input(true));
        assert!(!d.active);
    }

    #[test]
    fn battery_reason_wins_when_both_rules_fire() {
        let d = decide_eco(&power(true, 10, 1), &input(true));
        assert!(d.active);
        assert_eq!(d.reason, EcoReason::Battery);
    }

    #[test]
    fn eco_only_shortens_the_buffer_and_only_while_enabled() {
        let settings = |buffer_seconds, adaptive_eco| Settings {
            buffer_seconds,
            adaptive_eco,
            ..Settings::default()
        };
        let live = |s: &Settings, active| effective_config(s, active).buffer_seconds;

        assert_eq!(live(&settings(60, true), false), 60);
        assert_eq!(live(&settings(60, true), true), ECO_BUFFER_SECONDS);
        // Never raised above a shorter configured buffer.
        assert_eq!(live(&settings(15, true), true), 15);
        // Switched off while the loop still thinks ECO is active.
        assert_eq!(live(&settings(60, false), true), 60);
        // Nothing but the buffer changes.
        assert_eq!(effective_config(&settings(60, true), true).target_fps, 60);
    }

    #[test]
    fn hysteresis_waits_for_the_window_in_both_directions() {
        let mut h = EcoHysteresis::new(6_000);
        assert_eq!(h.tick(true, 0), None);
        assert_eq!(h.tick(true, 5_999), None);
        assert_eq!(h.tick(true, 6_000), Some(true));
        h.commit(true);
        assert!(h.is_active());

        // Clearing also waits.
        assert_eq!(h.tick(false, 7_000), None);
        assert_eq!(h.tick(false, 13_000), Some(false));
        h.commit(false);
        assert!(!h.is_active());
    }

    #[test]
    fn a_ram_blip_does_not_shrink_the_buffer() {
        let mut h = EcoHysteresis::new(6_000);
        assert_eq!(h.tick(false, 0), None);
        assert_eq!(h.tick(false, 6_000), Some(false));
        h.commit(false);
        // 2 s of "active", then back: never applied.
        assert_eq!(h.tick(true, 7_000), None);
        assert_eq!(h.tick(false, 9_000), None);
        assert_eq!(h.tick(false, 15_000), None);
        assert!(!h.is_active());
    }
}

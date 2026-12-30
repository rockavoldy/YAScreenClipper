//! Global shortcuts, without a plugin layer.
//!
//! `Alt + C`       ➜ flush the rolling buffer to disk (the money shortcut)
//! `Alt + Shift+C` ➜ arm / disarm the buffer
//!
//! Either action can instead be bound to a numbered controller button
//! (`Pad+0`, `Pad+1`, ...) through [`crate::platform::gamepad`]; the same
//! `settings.json` fields hold both forms via [`Binding`].
//!
//! The OS callback must return in microseconds: it does nothing but push the
//! action onto a channel, otherwise Windows considers the hook unresponsive and
//! silently unregisters it mid-game.
//!
//! **Threading:** `GlobalHotKeyManager` creates a hidden window and needs a
//! message loop on the thread that created it. It is constructed inside
//! `Application::run`, whose Windows loop is `GetMessageW(NULL)` +
//! `DispatchMessageW`, so `WM_HOTKEY` is dispatched for it there.

use global_hotkey::hotkey::HotKey;

use crate::platform::gamepad::GamepadButton;

/// The two things a hotkey can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    Save,
    Toggle,
}

impl HotkeyAction {
    /// The name the settings page uses.
    pub fn label(self) -> &'static str {
        match self {
            HotkeyAction::Save => "Save replay",
            HotkeyAction::Toggle => "Arm / disarm",
        }
    }
}

/// Parses a stored accelerator. Kept separate from [`validate`] because
/// `rebind` needs to inspect the *previous* value without re-validating it: a
/// settings file written by an older build may contain something we would
/// reject today, and that must not wedge rebinding.
pub fn parse(accelerator: &str) -> Result<HotKey, String> {
    accelerator
        .parse::<HotKey>()
        .map_err(|e| format!("invalid shortcut '{accelerator}': {e}"))
}

/// Parses + rejects combos that Windows would treat as dangerous (a bare key
/// with no modifier can hijack typing in every app).
pub fn validate(accelerator: &str) -> Result<HotKey, String> {
    let hotkey = parse(accelerator)?;
    let has_modifier = !hotkey.mods.is_empty();
    if has_modifier {
        Ok(hotkey)
    } else {
        Err(format!(
            "'{accelerator}' needs a modifier (Alt, Ctrl, Shift or Win) — Windows reserves bare keys for typing"
        ))
    }
}

/// One stored hotkey value: either a keyboard accelerator or a controller
/// button. Both share the `settings.json` fields, so a user can rebind an
/// action from `Alt+C` to `Pad+0` without a settings migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    Keyboard(HotKey),
    Gamepad(GamepadButton),
}

impl Binding {
    /// Parses either form. A `Pad+…` prefix selects the gamepad backend before
    /// the keyboard parser ever runs, so the two namespaces cannot collide.
    pub fn parse(accelerator: &str) -> Result<Self, String> {
        if let Some(button) = GamepadButton::parse(accelerator) {
            return Ok(Self::Gamepad(button));
        }
        validate(accelerator).map(Self::Keyboard)
    }

    pub fn keyboard_id(self) -> Option<u32> {
        match self {
            Self::Keyboard(key) => Some(key.id()),
            Self::Gamepad(_) => None,
        }
    }
}

/// Same as [`Binding::parse`], spelled for call sites that used [`validate`].
pub fn validate_binding(accelerator: &str) -> Result<Binding, String> {
    Binding::parse(accelerator)
}

/// Canonical form used for conflict checks: `Pad+0` and `pad+button 0` are the
/// same binding. Keyboard accelerators are left untouched (global-hotkey is
/// already case-insensitive, and the stored spelling is the user's).
pub fn normalize_binding(accelerator: &str) -> String {
    match GamepadButton::parse(accelerator) {
        Some(button) => button.accelerator(),
        None => accelerator.to_string(),
    }
}

/// Label for the settings badge: "Alt+C" stays as-is, `Pad+0` reads as
/// "Button 0" instead of exposing the storage format.
pub fn binding_label(accelerator: &str) -> String {
    match GamepadButton::parse(accelerator) {
        Some(button) => button.label(),
        None => accelerator.to_string(),
    }
}

/// Formats a chord the way `acceleratorFromEvent` in the old settings panel
/// did: `Ctrl+Alt+Shift+Win+Key`, resulting in strings the existing
/// `settings.json` already contains.
///
/// Returns `None` for modifier-only presses and for keys that cannot be part
/// of a global shortcut (arrows, media keys, Escape = cancel), so the recorder
/// badge simply keeps waiting.
pub fn accelerator_from_chord(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    // A modifier on its own is not a combo yet.
    if matches!(
        key,
        "control"
            | "ctrl"
            | "alt"
            | "option"
            | "shift"
            | "platform"
            | "super"
            | "meta"
            | "cmd"
            | "cap"
            | "capslock"
            | "tab"
            | "escape"
            | "fn"
    ) {
        return None;
    }

    let token = single_char_token(key).or_else(|| function_key_token(key))?;

    let mut parts: Vec<&str> = Vec::new();
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if win {
        parts.push("Win");
    }
    // Windows reserves bare keys for typing, so a modifier-less chord is not a
    // valid global shortcut even though it is a valid combination.
    if parts.is_empty() {
        return None;
    }
    parts.push(&token);
    Some(parts.join("+"))
}

fn single_char_token(key: &str) -> Option<String> {
    if key == " " || key == "space" {
        return Some("Space".to_string());
    }
    let mut chars = key.chars();
    let (first, rest) = (chars.next()?, chars.next());
    if rest.is_some() {
        return None;
    }
    if first.is_ascii_alphanumeric() {
        return Some(first.to_ascii_uppercase().to_string());
    }
    None
}

fn function_key_token(key: &str) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    let digits = lower.strip_prefix('f')?;
    let n: u32 = digits.parse().ok()?;
    if (1..=24).contains(&n) {
        Some(format!("F{n}"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_shipped_defaults() {
        assert!(parse("Alt+C").is_ok());
        assert!(parse("Alt+Shift+C").is_ok());
        // The parser is case-insensitive, so a hand-edited settings file is fine.
        assert!(parse("alt+c").is_ok());
    }

    #[test]
    fn rejects_a_bare_key_with_a_specific_message() {
        let err = validate("C").unwrap_err();
        assert!(
            err.contains("needs a modifier (Alt, Ctrl, Shift or Win)"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn keeps_a_modifier_chord() {
        assert!(validate("Ctrl+Alt+Shift+F9").is_ok());
    }

    #[test]
    fn formats_the_old_ui_order() {
        assert_eq!(
            accelerator_from_chord("c", true, true, false, false).unwrap(),
            "Ctrl+Alt+C"
        );
        assert_eq!(
            accelerator_from_chord("c", false, true, true, false).unwrap(),
            "Alt+Shift+C"
        );
        // The order is fixed, not press order: Ctrl, Alt, Shift, Win.
        assert_eq!(
            accelerator_from_chord("f9", true, true, true, true).unwrap(),
            "Ctrl+Alt+Shift+Win+F9"
        );
        assert_eq!(
            accelerator_from_chord("space", true, false, false, false).unwrap(),
            "Ctrl+Space"
        );
    }

    #[test]
    fn rejects_modifier_only_and_bare_chords() {
        for key in ["control", "alt", "shift", "platform", "capslock", "tab"] {
            assert_eq!(
                accelerator_from_chord(key, true, true, true, true),
                None,
                "{key} is not a valid key token"
            );
        }
        // A real key with no modifier is reserved for typing.
        assert_eq!(
            accelerator_from_chord("c", false, false, false, false),
            None
        );
        // Arrows / media keys are not global-shortcut tokens in this UI.
        assert_eq!(
            accelerator_from_chord("left", true, false, false, false),
            None
        );
        assert_eq!(
            accelerator_from_chord("mediatracknext", true, false, false, false),
            None
        );
    }

    #[test]
    fn function_keys_are_bounded() {
        assert!(accelerator_from_chord("f24", true, false, false, false).is_some());
        assert!(accelerator_from_chord("f25", true, false, false, false).is_none());
        assert!(accelerator_from_chord("f0", true, false, false, false).is_none());
    }

    #[test]
    fn round_trips_through_the_parser() {
        let formatted = accelerator_from_chord("c", false, true, true, false).unwrap();
        assert_eq!(formatted, "Alt+Shift+C");
        assert!(validate(&formatted).is_ok());
    }

    #[test]
    fn a_pad_value_parses_as_a_binding_not_a_keyboard_hotkey() {
        let binding = validate_binding("Pad+0").unwrap();
        assert_eq!(binding, Binding::Gamepad(GamepadButton::SOUTH));
        // The keyboard parser still refuses it: the two namespaces stay
        // separate even though they share a settings field.
        assert!(validate("Pad+0").is_err());
    }

    #[test]
    fn pad_values_normalise_for_conflict_checks() {
        assert_eq!(normalize_binding("pad+button 0"), "Pad+0");
        assert_eq!(normalize_binding("Alt+C"), "Alt+C");
        assert_eq!(binding_label("Pad+0"), "Button 0");
        assert_eq!(binding_label("Alt+C"), "Alt+C");
    }
}

// ---------------------------------------------------------------------------
// Runtime registration
// ---------------------------------------------------------------------------

/// The platform half of a registration.
///
/// Registering a global hotkey is a process-wide, exclusive operation: two
/// live `Alt+C` registrations cannot coexist. That is why the trait exists -
/// it lets the binding *logic* (which combo wins, in which order the old one is
/// released) be exercised without an OS. Tests register against a recorder, not
/// against the real manager.
pub trait Registrar {
    fn register(&self, key: HotKey) -> Result<(), String>;
    fn unregister(&self, key: HotKey) -> Result<(), String>;
}

impl Registrar for global_hotkey::GlobalHotKeyManager {
    fn register(&self, key: HotKey) -> Result<(), String> {
        global_hotkey::GlobalHotKeyManager::register(self, key).map_err(|e| e.to_string())
    }
    fn unregister(&self, key: HotKey) -> Result<(), String> {
        global_hotkey::GlobalHotKeyManager::unregister(self, key).map_err(|e| e.to_string())
    }
}

/// One action's binding, and whether it can fire. A keyboard combo is live only
/// while the OS has it registered for us; a controller button always is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    binding: Binding,
    live: bool,
}

const NO_MANAGER: &str = "global hotkeys are unavailable";

/// Registers `binding` if it needs an OS slot.
fn register(registrar: Option<&dyn Registrar>, binding: Binding) -> Result<(), String> {
    match binding {
        Binding::Keyboard(key) => registrar.ok_or(NO_MANAGER)?.register(key),
        Binding::Gamepad(_) => Ok(()),
    }
}

/// Gives back the OS slot `slot` holds, if it holds one.
fn release(registrar: Option<&dyn Registrar>, slot: Slot) {
    if let (true, Binding::Keyboard(key), Some(registrar)) = (slot.live, slot.binding, registrar) {
        if let Err(e) = registrar.unregister(key) {
            log::warn!("[yascreenclipper] could not unregister the old hotkey: {e}");
        }
    }
}

/// Swaps one binding, **registering the new keyboard combo before
/// unregistering the old one** (the ordering inherited from the Tauri build).
///
/// That ordering is what makes a conflict safe: if the new combo is already
/// owned by another app, `register` fails and the old binding is still live, so
/// the user is never left with no hotkey at all. A binding that was never
/// registered has nothing to release, and choosing it again retries it.
fn swap_binding(
    registrar: Option<&dyn Registrar>,
    old: Slot,
    new: Binding,
) -> Result<Slot, String> {
    if old.live && old.binding == new {
        return Ok(old); // no-op; re-registering would fail
    }
    register(registrar, new)?;
    // Only now is it safe to drop the old one.
    release(registrar, old);
    Ok(Slot {
        binding: new,
        live: true,
    })
}

/// The live bindings.
///
/// Owns the OS registrations for exactly as long as the app runs and keeps the
/// id → action map the controller uses.
pub struct Registered {
    /// `None` when the OS would not give us a hotkey manager at all. Controller
    /// bindings still work then.
    registrar: Option<Box<dyn Registrar>>,
    save: Slot,
    toggle: Slot,
}

impl Registered {
    /// Registers both stored accelerators with the OS, each on its own: one
    /// combo being taken must not cost the user the other.
    ///
    /// Always returns something usable, plus a message naming whatever could
    /// not be registered.
    pub fn install(save: &str, toggle: &str) -> (Self, Option<String>) {
        let registrar = match global_hotkey::GlobalHotKeyManager::new() {
            Ok(manager) => Some(Box::new(manager) as Box<dyn Registrar>),
            Err(e) => {
                log::warn!("[yascreenclipper] could not create the hotkey manager: {e}");
                None
            }
        };
        Self::install_with(registrar, save, toggle)
    }

    /// [`Self::install`] with the OS half injected.
    pub fn install_with(
        registrar: Option<Box<dyn Registrar>>,
        save: &str,
        toggle: &str,
    ) -> (Self, Option<String>) {
        let mut failed: Vec<String> = Vec::new();
        let mut bind = |action: HotkeyAction, stored: &str, fallback: &str| {
            let (binding, name) = match Binding::parse(stored) {
                Ok(binding) => (binding, stored),
                Err(e) => {
                    log::warn!("[yascreenclipper] hotkey '{stored}' unusable: {e}");
                    let binding = Binding::parse(fallback).expect("the default hotkeys parse");
                    (binding, fallback)
                }
            };
            let result = register(registrar.as_deref(), binding);
            if let Err(e) = &result {
                log::warn!("[yascreenclipper] could not register '{name}': {e}");
                failed.push(format!("{name} ({})", action.label()));
            }
            Slot {
                binding,
                live: result.is_ok(),
            }
        };
        let save = bind(HotkeyAction::Save, save, "Alt+C");
        let toggle = bind(HotkeyAction::Toggle, toggle, "Alt+Shift+C");

        let problem = (!failed.is_empty()).then(|| {
            let names = failed.join(" and ");
            if registrar.is_none() {
                format!("Windows refused global hotkeys: {names} will not work.")
            } else {
                format!("{names} unavailable, probably used by another app. Change it in Settings.")
            }
        });
        (
            Self {
                registrar,
                save,
                toggle,
            },
            problem,
        )
    }

    fn slot_mut(&mut self, action: HotkeyAction) -> &mut Slot {
        match action {
            HotkeyAction::Save => &mut self.save,
            HotkeyAction::Toggle => &mut self.toggle,
        }
    }

    /// Swaps one binding in place. On success, returns what it replaced so the
    /// caller can [`restore`](Self::restore) it if a later step fails.
    pub fn rebind(
        &mut self,
        action: HotkeyAction,
        new_accelerator: &str,
    ) -> Result<Slot, String> {
        let new = Binding::parse(new_accelerator)?;
        if self.registrar.is_none() && matches!(new, Binding::Keyboard(_)) {
            return Err(format!("'{new_accelerator}' cannot be used: {NO_MANAGER}"));
        }
        let old = *self.slot_mut(action);
        *self.slot_mut(action) = swap_binding(self.registrar.as_deref(), old, new)
            .map_err(|e| format!("'{new_accelerator}' is already in use ({e})"))?;
        Ok(old)
    }

    /// Undoes a [`rebind`](Self::rebind).
    pub fn restore(&mut self, action: HotkeyAction, previous: Slot) {
        let current = *self.slot_mut(action);
        if current.binding == previous.binding {
            // The rebind only retried the same combo. If that made it work,
            // there is no reason to break it again.
            return;
        }
        let registrar = self.registrar.as_deref();
        let restored = if previous.live {
            swap_binding(registrar, current, previous.binding).unwrap_or_else(|e| {
                log::warn!("[yascreenclipper] could not restore the previous hotkey: {e}");
                release(registrar, current);
                Slot {
                    live: false,
                    ..previous
                }
            })
        } else {
            release(registrar, current);
            previous
        };
        *self.slot_mut(action) = restored;
    }

    /// Which action a keyboard hotkey id maps to, if any.
    pub fn action_for(&self, id: u32) -> Option<HotkeyAction> {
        if self.save.binding.keyboard_id() == Some(id) {
            Some(HotkeyAction::Save)
        } else if self.toggle.binding.keyboard_id() == Some(id) {
            Some(HotkeyAction::Toggle)
        } else {
            None
        }
    }

    /// Whether any action waits for a gamepad button.
    pub fn uses_gamepad(&self) -> bool {
        [self.save, self.toggle]
            .iter()
            .any(|slot| matches!(slot.binding, Binding::Gamepad(_)))
    }

    /// Which action a gamepad button maps to, if any.
    pub fn action_for_button(&self, button: GamepadButton) -> Option<HotkeyAction> {
        if self.save.binding == Binding::Gamepad(button) {
            Some(HotkeyAction::Save)
        } else if self.toggle.binding == Binding::Gamepad(button) {
            Some(HotkeyAction::Toggle)
        } else {
            None
        }
    }
}

/// A stand-in for the OS, shared by every test that needs hotkeys. Registering
/// a real one is exclusive per process, so tests never do.
#[cfg(test)]
pub(crate) mod recorder {
    use super::{HotKey, Registrar, parse};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct Os {
        calls: Vec<&'static str>,
        /// Combos another app owns.
        taken: Vec<u32>,
        /// Combos registered for us.
        ours: Vec<u32>,
    }

    /// Clones share one fake OS, so a test can keep a handle after giving one
    /// away.
    #[derive(Default, Clone)]
    pub(crate) struct Recorder(Rc<RefCell<Os>>);

    fn id(accelerator: &str) -> u32 {
        parse(accelerator).unwrap().id()
    }

    impl Recorder {
        pub(crate) fn with_taken(combos: &[&str]) -> Self {
            let recorder = Self::default();
            recorder.0.borrow_mut().taken = combos.iter().map(|c| id(c)).collect();
            recorder
        }

        /// The other app lets go of everything.
        pub(crate) fn free_all(&self) {
            self.0.borrow_mut().taken.clear();
        }

        pub(crate) fn take(&self, combo: &str) {
            self.0.borrow_mut().taken.push(id(combo));
        }

        /// Whether pressing `combo` would reach the app.
        pub(crate) fn holds(&self, combo: &str) -> bool {
            self.0.borrow().ours.contains(&id(combo))
        }

        /// Everything asked of the OS since the last call.
        pub(crate) fn drain_calls(&self) -> Vec<&'static str> {
            std::mem::take(&mut self.0.borrow_mut().calls)
        }
    }

    impl Registrar for Recorder {
        fn register(&self, key: HotKey) -> Result<(), String> {
            let mut os = self.0.borrow_mut();
            os.calls.push("register");
            if os.taken.contains(&key.id()) || os.ours.contains(&key.id()) {
                return Err("combo is taken".to_string());
            }
            os.ours.push(key.id());
            Ok(())
        }
        fn unregister(&self, key: HotKey) -> Result<(), String> {
            let mut os = self.0.borrow_mut();
            os.calls.push("unregister");
            let before = os.ours.len();
            os.ours.retain(|id| *id != key.id());
            if os.ours.len() == before {
                return Err("combo was never registered".to_string());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod registration_tests {
    use super::recorder::Recorder;
    use super::*;

    fn install(os: &Recorder, save: &str, toggle: &str) -> (Registered, Option<String>) {
        Registered::install_with(Some(Box::new(os.clone())), save, toggle)
    }

    /// Both defaults registered, with the start-up calls already drained.
    fn installed(os: &Recorder) -> Registered {
        let (reg, problem) = install(os, "Alt+C", "Alt+Shift+C");
        assert_eq!(problem, None);
        os.drain_calls();
        reg
    }

    fn action(reg: &Registered, combo: &str) -> Option<HotkeyAction> {
        reg.action_for(parse(combo).unwrap().id())
    }

    const SAVE: Option<HotkeyAction> = Some(HotkeyAction::Save);
    const TOGGLE: Option<HotkeyAction> = Some(HotkeyAction::Toggle);

    #[test]
    fn a_corrupt_stored_combo_falls_back_to_the_default() {
        // A corrupt settings.json must not stop the app from opening.
        let os = Recorder::default();
        let (reg, problem) = install(&os, "not+a+hotkey", "");
        assert_eq!(problem, None);
        assert_eq!(action(&reg, "Alt+C"), SAVE);
        assert_eq!(action(&reg, "Alt+Shift+C"), TOGGLE);
        assert!(os.holds("Alt+C") && os.holds("Alt+Shift+C"));
    }

    #[test]
    fn the_two_actions_never_alias_each_other() {
        let reg = installed(&Recorder::default());
        assert_eq!(action(&reg, "Alt+C"), SAVE);
        assert_eq!(action(&reg, "Alt+Shift+C"), TOGGLE);
    }

    #[test]
    fn one_taken_combo_does_not_cost_the_other() {
        for (taken, free) in [("Alt+C", "Alt+Shift+C"), ("Alt+Shift+C", "Alt+C")] {
            let os = Recorder::with_taken(&[taken]);
            let (_reg, problem) = install(&os, "Alt+C", "Alt+Shift+C");
            assert!(os.holds(free), "{free} must still work");
            let problem = problem.expect("the user must be told");
            assert!(problem.contains(&format!("{taken} (")), "{problem}");
            assert!(!problem.contains(&format!("{free} (")), "{problem}");
        }
    }

    #[test]
    fn a_combo_taken_at_startup_can_be_rebound() {
        let os = Recorder::with_taken(&["Alt+C"]);
        let (mut reg, _) = install(&os, "Alt+C", "Alt+Shift+C");
        os.drain_calls();

        reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap();
        assert!(os.holds("Ctrl+Alt+F9"), "the new combo must really work");
        assert_eq!(action(&reg, "Ctrl+Alt+F9"), SAVE);
        // The old combo belongs to the other app, so it is not ours to release.
        assert_eq!(os.drain_calls(), vec!["register"]);
    }

    #[test]
    fn choosing_the_same_combo_again_retries_it() {
        let os = Recorder::with_taken(&["Alt+C"]);
        let (mut reg, _) = install(&os, "Alt+C", "Alt+Shift+C");
        assert!(reg.rebind(HotkeyAction::Save, "Alt+C").is_err());
        os.free_all();
        reg.rebind(HotkeyAction::Save, "Alt+C").unwrap();
        assert!(os.holds("Alt+C"));
    }

    #[test]
    fn without_a_manager_only_controller_buttons_can_be_bound() {
        let (mut reg, problem) = Registered::install_with(None, "Alt+C", "Pad+1");
        let problem = problem.expect("the keyboard combo does not work");
        assert!(problem.contains("Alt+C") && !problem.contains("Pad+1"), "{problem}");

        for combo in ["Ctrl+Alt+F9", "Alt+C"] {
            assert!(reg.rebind(HotkeyAction::Save, combo).is_err(), "{combo}");
        }
        reg.rebind(HotkeyAction::Save, "Pad+0").unwrap();
        assert_eq!(reg.action_for_button(GamepadButton::SOUTH), SAVE);
    }

    #[test]
    fn rebind_rejects_a_modifierless_combo_and_keeps_the_old_binding() {
        let os = Recorder::default();
        let mut reg = installed(&os);
        let err = reg.rebind(HotkeyAction::Save, "C").unwrap_err();
        assert!(err.contains("needs a modifier"), "{err}");
        assert_eq!(action(&reg, "Alt+C"), SAVE);
        assert!(os.holds("Alt+C"));
    }

    #[test]
    fn rebind_to_the_same_combo_is_a_noop() {
        let os = Recorder::default();
        let mut reg = installed(&os);
        assert!(reg.rebind(HotkeyAction::Save, "Alt+C").is_ok());
        assert_eq!(os.drain_calls(), Vec::<&str>::new());
        assert_eq!(action(&reg, "Alt+C"), SAVE);
    }

    /// The ordering contract: the new combo is registered *before* the old one
    /// is released, so a conflict leaves the user with a working hotkey.
    #[test]
    fn rebind_moves_the_binding_registering_first() {
        let os = Recorder::default();
        let mut reg = installed(&os);
        reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap();
        assert_eq!(os.drain_calls(), vec!["register", "unregister"]);
        assert_eq!(action(&reg, "Ctrl+Alt+F9"), SAVE);
        // The old combo no longer maps to anything.
        assert_eq!(action(&reg, "Alt+C"), None);
        assert!(!os.holds("Alt+C"));
    }

    /// ...and when the new combo is refused, the old one is never released.
    #[test]
    fn a_refused_combo_leaves_the_old_binding_live() {
        let os = Recorder::with_taken(&["Ctrl+Alt+F9"]);
        let mut reg = installed(&os);
        let err = reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap_err();
        assert!(err.contains("combo is taken"), "{err}");
        assert_eq!(os.drain_calls(), vec!["register"]);
        assert!(os.holds("Alt+C"));
        assert_eq!(action(&reg, "Alt+C"), SAVE);
    }

    #[test]
    fn a_pad_binding_never_reaches_the_os_registrar() {
        let os = Recorder::default();
        let mut reg = installed(&os);
        reg.rebind(HotkeyAction::Save, "Pad+0").unwrap();
        // The old keyboard slot is released, but the pad button is not
        // registered with the global-hotkey manager.
        assert_eq!(os.drain_calls(), vec!["unregister"]);
        // Moving back registers only the keyboard combo.
        reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap();
        assert_eq!(os.drain_calls(), vec!["register"]);
    }

    #[test]
    fn a_pad_binding_round_trips_through_the_registry() {
        let os = Recorder::default();
        let (mut reg, problem) = install(&os, "Pad+0", "Alt+Shift+C");
        assert_eq!(problem, None);
        assert_eq!(reg.action_for_button(GamepadButton::SOUTH), SAVE);
        // The old keyboard combo is gone: one action has one binding.
        assert_eq!(action(&reg, "Alt+C"), None);

        reg.rebind(HotkeyAction::Save, "Pad+7").unwrap();
        assert_eq!(reg.action_for_button(GamepadButton::RIGHT_TRIGGER), SAVE);
        assert_eq!(reg.action_for_button(GamepadButton::SOUTH), None);
    }

    #[test]
    fn restore_brings_the_previous_combo_back() {
        let os = Recorder::default();
        let mut reg = installed(&os);
        let previous = reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap();
        reg.restore(HotkeyAction::Save, previous);
        assert!(os.holds("Alt+C") && !os.holds("Ctrl+Alt+F9"));
        assert_eq!(action(&reg, "Alt+C"), SAVE);
        assert_eq!(action(&reg, "Ctrl+Alt+F9"), None);
    }

    #[test]
    fn restore_never_leaves_the_rejected_combo_behind() {
        // The previous combo was not ours to begin with...
        let os = Recorder::with_taken(&["Alt+C"]);
        let (mut reg, _) = install(&os, "Alt+C", "Alt+Shift+C");
        let previous = reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap();
        reg.restore(HotkeyAction::Save, previous);
        assert!(!os.holds("Ctrl+Alt+F9"));

        // ...or another app grabbed it in the meantime.
        let os = Recorder::default();
        let mut reg = installed(&os);
        let previous = reg.rebind(HotkeyAction::Save, "Ctrl+Alt+F9").unwrap();
        os.take("Alt+C");
        reg.restore(HotkeyAction::Save, previous);
        assert!(!os.holds("Ctrl+Alt+F9"));
        // Known to be dead, so picking it again retries.
        os.free_all();
        reg.rebind(HotkeyAction::Save, "Alt+C").unwrap();
        assert!(os.holds("Alt+C"));
    }
}

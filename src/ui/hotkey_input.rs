//! Hotkey recording.
//!
//! Click a badge, press a chord **or a controller button**, done. The badge is
//! an ordinary element with a click handler. Key presses arrive through the
//! deck's `on_key_down`; controller buttons, and combos that are already
//! registered, reach the controller from its own drains. It decides whether a
//! press is recorded or fired, so one press can never do both.
//!
//! The formatting rules live in [`crate::platform::hotkeys::accelerator_from_chord`]
//! and produce exactly the `"Ctrl+Alt+Shift+F9"` shape the old
//! `acceleratorFromEvent` produced, so strings already in `settings.json` stay
//! valid. Gamepad presses are stored as `"Pad+<n>"` (see
//! [`crate::platform::gamepad`]) in the same field.
//!
//! Ordering contract, inherited from the Tauri build and **not** to be
//! "simplified": the new chord is registered with the OS *before* the settings
//! file is written. A conflict therefore fails the whole patch and leaves the
//! old binding live, instead of persisting a hotkey that does not work.

use gpui_kit::{Context, KeyDownEvent, Window};

use crate::platform::hotkeys::HotkeyAction;
use crate::ui::deck::Deck;

impl Deck {
    /// Arms the recorder for `action` and moves keyboard focus to the deck root
    /// so the next chord arrives at [`Deck::record_hotkey_key`].
    pub fn begin_hotkey_capture(
        &mut self,
        action: HotkeyAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        self.ask(cx, |controller| {
            controller.begin_hotkey_capture(action);
            Vec::new()
        });
    }

    /// Feeds one key press into the recorder.
    ///
    /// Escape cancels; modifier-only presses and unsupported keys keep waiting.
    pub fn record_hotkey_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.snapshot.recording_hotkey.is_none() {
            return;
        }
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" {
            self.ask(cx, |controller| {
                controller.cancel_hotkey_capture();
                Vec::new()
            });
            return;
        }

        if let Some(chord) = crate::platform::hotkeys::accelerator_from_chord(
            &keystroke.key,
            keystroke.modifiers.control,
            keystroke.modifiers.alt,
            keystroke.modifiers.shift,
            keystroke.modifiers.platform,
        ) {
            self.ask(cx, |controller| controller.record_binding(chord));
        }
    }

    /// Badge label: the chord / pad button, or a prompt while recording.
    pub fn hotkey_badge_label(&self, action: HotkeyAction, accelerator: &str) -> String {
        if self.snapshot.recording_hotkey == Some(action) {
            "PRESS A KEY OR PAD BUTTON… (Esc cancels)".to_string()
        } else {
            crate::platform::hotkeys::binding_label(accelerator)
        }
    }
}

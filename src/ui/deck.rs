//! The control deck: one window, two views.
//!
//! ```text
//! [native Windows titlebar]
//! ┌─────────────────────────────────────────────────────────┐
//! │  CAPTURE                                                │
//! │   [ Arm ] [ Save ] [ Last 30 s ]   NVENC · H.264        │
//! │   telemetry rows                                        │
//! └─────────────────────────────────────────────────────────┘
//! footer: ARMED · 12.0 Mbps · 60 fps · 17.0 MB     Settings v1.4.2
//! ```
//!
//! Settings is a second full-window view rather than another section, so a long
//! settings page never buries the capture controls.
//!
//! # What lives here
//!
//! Only how things look: which view is open, the input and slider widgets, and
//! the folder picker. What the app *does* is decided by the
//! [`Controller`](crate::controller::Controller). The deck shows its
//! [`Snapshot`] and sends it intents and settings patches, through
//! `runtime::driver`, which keeps blocking work off the render path.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::InputEvent;
use gpui_kit::AppContext as _;
use gpui_kit::*;

use crate::controller::{Controller, Effect, Intent, Snapshot};
use crate::format;
use crate::state::SettingsPatch;
use crate::ui::bitrate::{BitrateEdit, SETTLE};
use crate::ui::capture_card as capture;
use crate::ui::theme::Palette;

/// Which full-window view is showing. Settings replaces the deck rather than
/// scrolling below it, so a long settings page never buries the capture controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Deck,
    Settings,
}

/// The main window's root view.
pub struct Deck {
    controller: Entity<Controller>,
    /// The controller's state as of the last change.
    pub snapshot: Snapshot,
    /// Needed to echo text back into the bitrate field, which requires a
    /// `&mut Window`.
    window_handle: AnyWindowHandle,

    pub view: View,

    /// Root focus handle. The deck owns focus so `on_key_down` can capture the
    /// next chord while recording a hotkey (a chord must never reach a widget
    /// shortcut mid-recording).
    pub focus: FocusHandle,

    /// Monitors enumerated at startup, for the Display row.
    pub monitors: Vec<crate::media::recorder::MonitorInfo>,

    // --- settings controls ------------------------------------------------
    // Slider and input state must outlive a frame, so the entities are owned
    // by the deck and created once. Slider `Release` events persist, which
    // keeps `settings.save()` off the drag path; a typed or stepped bitrate is
    // applied once it settles (see `BitrateEdit`) or the field loses focus.
    pub bitrate_input: Entity<gpui_kit::component::input::InputState>,
    bitrate_edit: BitrateEdit,
    /// Applies `bitrate_edit` when it runs out. Dropping it cancels it.
    bitrate_timer: Option<Task<()>>,
    pub game_volume_slider: Entity<gpui_kit::component::slider::SliderState>,
    pub mic_volume_slider: Entity<gpui_kit::component::slider::SliderState>,
}

impl Deck {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        controller: Entity<Controller>,
    ) -> Self {
        let snapshot = controller.read(cx).snapshot().clone();
        let settings = &snapshot.settings;

        let focus = cx.focus_handle();

        let bitrate_input = cx.new(|cx| {
            crate::ui::settings::bitrate_input_state(window, cx, settings.bitrate_kbps)
        });
        let game_volume_slider = cx.new(|_| {
            crate::ui::settings::slider_state(
                crate::ui::settings::VOLUME_MIN,
                crate::ui::settings::VOLUME_MAX,
                crate::ui::settings::VOLUME_STEP,
                settings.game_volume,
            )
        });
        let mic_volume_slider = cx.new(|_| {
            crate::ui::settings::slider_state(
                crate::ui::settings::VOLUME_MIN,
                crate::ui::settings::VOLUME_MAX,
                crate::ui::settings::VOLUME_STEP,
                settings.mic_volume,
            )
        });

        cx.observe(&controller, |deck, controller, cx| {
            deck.snapshot = controller.read(cx).snapshot().clone();
            cx.notify();
        })
        .detach();

        let deck = Self {
            controller,
            snapshot,
            window_handle: window.window_handle(),
            view: View::Deck,
            focus,
            monitors: crate::media::recorder::enumerate_monitors(),
            bitrate_input,
            bitrate_edit: BitrateEdit::default(),
            bitrate_timer: None,
            game_volume_slider,
            mic_volume_slider,
        };
        // Bitrate: `Change` only notes what was typed, so that "30000" does
        // not restart the encoder at "3000" on the way. `Blur` applies it at
        // once and puts rejected text back to the applied value.
        cx.subscribe(
            &deck.bitrate_input.clone(),
            |deck, state, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let text = state.read(cx).value();
                    let applied = deck.snapshot.settings.bitrate_kbps;
                    let pending = deck.bitrate_edit.typed(&text, applied);
                    deck.settle_bitrate_later(pending, cx);
                }
                InputEvent::Blur => {
                    let text = state.read(cx).value();
                    if crate::ui::settings::parse_bitrate(&text).is_some() {
                        deck.commit_bitrate(cx);
                        // They differ if the text was written another way.
                        let applied = deck.snapshot.settings.bitrate_kbps.to_string();
                        if *text != *applied {
                            deck.revert_bitrate_text(cx);
                        }
                    } else {
                        deck.bitrate_timer = None;
                        deck.bitrate_edit.settle();
                        deck.revert_bitrate_text(cx);
                        deck.ask(cx, |controller| {
                            controller.warn(
                                "Bitrate unchanged",
                                "Enter a value from 3000 to 30000 kbps.",
                            );
                            Vec::new()
                        });
                    }
                }
                _ => {}
            },
        )
        .detach();
        // Slider releases persist; `Change` only repaints.
        cx.subscribe(
            &deck.game_volume_slider.clone(),
            |deck, _state, event: &gpui_kit::component::slider::SliderEvent, cx| {
                if let Some(value) = released_value(event) {
                    deck.apply_patch(
                        SettingsPatch {
                            game_volume: Some(value),
                            ..Default::default()
                        },
                        cx,
                    );
                }
            },
        )
        .detach();
        cx.subscribe(
            &deck.mic_volume_slider.clone(),
            |deck, _state, event: &gpui_kit::component::slider::SliderEvent, cx| {
                if let Some(value) = released_value(event) {
                    deck.apply_patch(
                        SettingsPatch {
                            mic_volume: Some(value),
                            ..Default::default()
                        },
                        cx,
                    );
                }
            },
        )
        .detach();

        deck
    }

    // -----------------------------------------------------------------------
    // Requests
    // -----------------------------------------------------------------------

    /// Asks the controller for something. The snapshot is current when this
    /// returns, so the caller can read what the change came to.
    pub(crate) fn ask(
        &mut self,
        cx: &mut Context<Self>,
        ask: impl FnOnce(&mut Controller) -> Vec<Effect>,
    ) {
        crate::runtime::driver::dispatch(&self.controller, cx, ask).detach();
        self.snapshot = self.controller.read(cx).snapshot().clone();
        cx.notify();
    }

    pub fn handle_intent(&mut self, intent: Intent, cx: &mut Context<Self>) {
        self.ask(cx, |controller| controller.handle(intent));
    }

    pub fn apply_patch(&mut self, patch: SettingsPatch, cx: &mut Context<Self>) {
        self.ask(cx, |controller| controller.change_settings(patch));
    }

    /// Steps the bitrate by `delta` kbps, clamping to the numeric range. The
    /// result shows in the field at once and is applied when it settles.
    pub fn step_bitrate(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        let applied = self.snapshot.settings.bitrate_kbps;
        let next = self.bitrate_edit.stepped(delta, applied);
        // `set_value` emits no `Change`, so the timer is started from here.
        self.bitrate_input.update(cx, |state, cx| {
            state.set_value(next.to_string(), window, cx);
        });
        self.settle_bitrate_later(next != applied, cx);
    }

    /// Restarts the settle timer, or only cancels it if nothing is `pending`.
    fn settle_bitrate_later(&mut self, pending: bool, cx: &mut Context<Self>) {
        self.bitrate_timer = pending.then(|| {
            cx.spawn(async move |deck, cx| {
                cx.background_executor().timer(SETTLE).await;
                deck.update(cx, |deck, cx| deck.commit_bitrate(cx)).ok();
            })
        });
    }

    /// Applies the bitrate being edited, if there is one.
    fn commit_bitrate(&mut self, cx: &mut Context<Self>) {
        self.bitrate_timer = None;
        if let Some(value) = self.bitrate_edit.settle() {
            self.apply_patch(
                SettingsPatch {
                    bitrate_kbps: Some(value),
                    ..Default::default()
                },
                cx,
            );
            // It could not be saved: do not leave the field claiming otherwise.
            if self.snapshot.settings.bitrate_kbps != value {
                self.revert_bitrate_text(cx);
            }
        }
    }

    /// Reverts the bitrate field to the applied setting, used when blur leaves
    /// rejected text behind or a change could not be saved. Goes through the
    /// stored window handle because `set_value` needs a `&mut Window`; silently
    /// skips if it is gone.
    pub fn revert_bitrate_text(&mut self, cx: &mut Context<Self>) {
        let handle = self.window_handle;
        let canonical = self.snapshot.settings.bitrate_kbps.to_string();
        let input = self.bitrate_input.clone();
        let _ = handle.update(cx, |_, window, cx| {
            input.update(cx, |state, cx| {
                state.set_value(canonical, window, cx);
            });
        });
    }

    /// Opens the folder picker and applies the choice.
    pub fn choose_output_folder(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |deck, cx| {
            let Some(path) = crate::platform::dialog::pick_folder(cx).await else {
                return; // cancelled or unavailable
            };
            deck.update(cx, |deck, cx| {
                deck.apply_patch(
                    SettingsPatch {
                        output_dir: Some(path.to_string_lossy().to_string()),
                        ..Default::default()
                    },
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Render
    // -----------------------------------------------------------------------

    fn armed(&self) -> bool {
        capture::is_armed(self.snapshot.stats.state)
    }
}

/// The integer a slider released at. `Release` only (not `Change`), so dragging
/// does not write `settings.json` on every frame.
pub(crate) fn released_value(event: &gpui_kit::component::slider::SliderEvent) -> Option<u32> {
    use gpui_kit::component::slider::{SliderEvent, SliderValue};
    let SliderEvent::Release(value) = event else {
        return None;
    };
    let raw = match value {
        SliderValue::Single(v) => *v,
        SliderValue::Range(start, _) => *start,
    };
    Some(raw.round().max(0.0) as u32)
}

impl Focusable for Deck {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Deck {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::new();
        let armed = self.armed();
        // Stock widgets resolve their colors through the component theme that
        // `ui::theme::init` installed; nothing to do here.

        let mut deck_body = div()
            .id("deck-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_4()
            .p_4()
            .overflow_y_scroll();
        deck_body = match self.view {
            View::Deck => deck_body.child(self.render_capture_section(palette, cx)),
            View::Settings => deck_body.child(self.render_settings(palette, cx)),
        };

        div()
            .id("deck-root")
            .flex()
            .flex_col()
            .size_full()
            .bg(palette.background)
            .text_color(palette.text)
            .font_family(crate::ui::theme::SANS)
            .track_focus(&self.focus)
            .focusable()
            .on_key_down(cx.listener(|deck, event: &KeyDownEvent, _window, cx| {
                deck.record_hotkey_key(event, cx);
            }))
            .child(deck_body)
            .child(self.render_status(palette))
            .child(self.render_footer(palette, armed, cx))
    }
}

// ---------------------------------------------------------------------------
// Status line and footer
// ---------------------------------------------------------------------------

impl Deck {
    /// One-line status strip above the footer. It never overlays content and
    /// never auto-dismisses: the latest event stays visible until the next one
    /// replaces it, so settings confirmations and save results read as panel
    /// state rather than popups.
    pub(crate) fn render_status(&self, palette: Palette) -> impl IntoElement {
        let (accent, title, body) = match &self.snapshot.status {
            Some(s) => (palette.tone(s.tone), s.title.clone(), Some(s.body.clone())),
            None => (palette.muted, "Ready".to_string(), None),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_4()
            .py_1()
            .child(div().size(px(6.0)).rounded_full().bg(accent))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child(title),
            )
            .children(body.map(|text| {
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family(crate::ui::theme::MONO)
                    .text_xs()
                    .text_color(palette.muted)
                    .truncate()
                    .child(text)
            }))
    }

    pub(crate) fn render_footer(
        &self,
        palette: Palette,
        armed: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let stats = &self.snapshot.stats;
        let dot = if armed { palette.ok } else { palette.muted };
        let summary = format!(
            "{} · {} · {} fps · {}",
            if armed { "ARMED" } else { "IDLE" },
            format::bitrate_mbps(stats.bitrate_kbps),
            stats.target_fps,
            format::bytes(stats.process_rss_bytes),
        );

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_4()
            .py_1()
            .bg(palette.chrome)
            .border_t_1()
            .border_color(palette.line)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(6.0)).rounded_full().bg(dot))
                    .child(
                        div()
                            .font_family(crate::ui::theme::MONO)
                            .text_xs()
                            .text_color(palette.muted)
                            .child(summary),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(
                        Button::new("toggle-settings")
                            .ghost()
                            .compact()
                            .label(if self.view == View::Settings {
                                "Back to deck"
                            } else {
                                "Settings"
                            })
                            .on_click(cx.listener(|deck, _ev, _window, cx| {
                                deck.view = match deck.view {
                                    View::Deck => View::Settings,
                                    View::Settings => View::Deck,
                                };
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .font_family(crate::ui::theme::MONO)
                            .text_xs()
                            .text_color(palette.muted)
                            .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                    ),
            )
    }
}

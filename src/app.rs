//! Application bootstrap.
//!
//! Order matters and mirrors the Tauri `setup` hook:
//!
//! 1. logging, the single-instance claim, then settings and shared state
//! 2. `gpui_kit::init` + theme
//! 3. **autostart reconciliation** (the setting wins over a stale registry key)
//! 4. tray icon and global hotkeys — both must be created on this thread
//! 5. the window
//! 6. the runtime loops
//! 7. launch-time behaviour: arm the buffer, prune old clips
//!
//! Everything that can fail is logged and the app keeps going. A missing tray
//! icon or a hotkey owned by another app must not stop the deck from opening.

use std::sync::mpsc::Receiver;
use std::sync::Arc;

use gpui_kit::*;

use crate::controller::Controller;
use crate::platform::hotkeys::Registered;
use crate::platform::instance::{self, Instance};
use crate::platform::tray::{self, Tray, TrayAction};
use crate::platform::{autostart, win32};
use crate::runtime::driver::{dispatch, MainWindow};
use crate::settings::Settings;
use crate::state::AppState;
use crate::ui::deck::Deck;

/// Keeps the tray icon: dropping it removes it from the notification area.
struct TrayHolder(#[allow(dead_code)] Option<Tray>);

impl Global for TrayHolder {}

/// What bootstrap hands over once the window is open.
struct Startup {
    instance: Instance,
    tray: Option<Tray>,
    tray_actions: Receiver<TrayAction>,
    hidden: bool,
}

pub fn run() {
    crate::logging::init(Settings::config_path().with_file_name("yascreenclipper.log"));

    // Before anything that reads or writes the settings: a second copy must
    // leave them alone.
    let Some(instance) = instance::claim() else {
        return;
    };
    log::info!("[yascreenclipper] version {} started", env!("CARGO_PKG_VERSION"));

    let state = Arc::new(AppState::new());

    // Reconcile autostart before the window opens: the *setting* is the source
    // of truth, so a corrupt settings.json can never leave an unwanted Run key,
    // and a user who deleted the key by hand gets it back. Skipped when the
    // file could not be read: then the setting is not known, only defaulted.
    if state.settings_are_known() {
        autostart::reconcile(state.settings_snapshot().launch_at_startup);
    }

    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        crate::ui::theme::init(cx);
        crate::platform::notify::init(cx);

        // Tray + hotkeys are created here, on the thread whose Win32 loop
        // `Application::run` owns. Both need a message loop on their creating
        // thread; GPUI's `GetMessageW(NULL)` pump services them.
        let (tray, tray_actions) = tray::install();
        let settings = state.settings_snapshot();
        // A hotkey conflict must not stop the app: the other hotkey, the deck
        // buttons and the tray menu still work, and the user can rebind.
        let (hotkeys, hotkey_problem) =
            Registered::install(&settings.hotkey_save, &settings.hotkey_toggle);
        // Windows started the app, not the user, so stay out of the way. Unless
        // there is something to show, or no tray icon to open the window with.
        let hidden = autostart::started_hidden()
            && tray.is_some()
            && state.settings_problem.is_none()
            && hotkey_problem.is_none();
        let controller = cx.new(|_| {
            let mut controller =
                Controller::new(Arc::clone(&state), hotkeys, autostart::set_enabled);
            if let Some(problem) = state.settings_problem.clone() {
                controller.startup_problem("Settings not loaded", problem);
            }
            if let Some(problem) = hotkey_problem {
                controller.startup_problem("Hotkey unavailable", problem);
            }
            controller
        });
        let startup = Startup {
            instance,
            tray,
            tray_actions,
            hidden,
        };

        // ------------------------------------------------------------------
        // Window
        // ------------------------------------------------------------------
        let options = WindowOptions {
            // Native Win32 decorations: the OS draws the titlebar, close /
            // minimize / maximize and the window menu, so there is no custom
            // chrome to keep in sync with the platform.
            titlebar: Some(TitlebarOptions {
                title: Some("YAScreenClipper".into()),
                ..Default::default()
            }),
            // The deck is a compact single column now that the clip library is
            // gone; settings scrolls within this same window.
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(760.0), px(400.0)),
                cx,
            ))),
            window_min_size: Some(size(px(640.0), px(320.0))),
            show: !hidden,
            focus: !hidden,
            ..Default::default()
        };

        // The window opens asynchronously, so whatever needs it waits for the task
        // in `on_deck_opened`.
        let controller_for_deck = controller.clone();
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| Deck::new(window, cx, controller_for_deck))
        });
        cx.spawn(async move |cx| match opening.await {
            Ok((window_handle, _deck)) => cx.update(|cx| {
                on_deck_opened(window_handle, controller, state, startup, cx)
            }),
            Err(e) => {
                log::error!("[yascreenclipper] could not open the deck: {e}");
                // Staying alive without a window would block every later launch.
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
}

/// Everything that needs the open window: always-on-top, the close handler, the
/// runtime loops and the launch tasks.
fn on_deck_opened(
    window_handle: AnyWindowHandle,
    controller: Entity<Controller>,
    state: Arc<AppState>,
    startup: Startup,
    cx: &mut App,
) {
    let Startup {
        instance,
        tray,
        tray_actions,
        hidden,
    } = startup;

    let hwnd = window_handle
        .update(cx, |_, window, _cx| win32::hwnd(window))
        .ok()
        .flatten()
        .unwrap_or(0);
    cx.set_global(MainWindow {
        hwnd,
        handle: window_handle,
        never_shown: hidden,
    });
    if state.settings_snapshot().always_on_top {
        win32::defer(cx, move || win32::set_topmost(hwnd, true));
    }

    // Close means hide when `minimize_to_tray` is on; the deck's titlebar
    // button does the same, and `on_window_should_close` covers the OS path
    // (Alt+F4, taskbar close). Without a tray icon there would be no way back
    // to a hidden window, so then it really closes, which quits the app through
    // gpui's last-window rule and stops the engine in `on_app_quit` below.
    let has_tray = tray.is_some();
    let state_for_close = Arc::clone(&state);
    window_handle
        .update(cx, |_, window, cx| {
            window.on_window_should_close(cx, move |_window, cx| {
                let hide = has_tray && state_for_close.settings_snapshot().minimize_to_tray;
                if hide {
                    // `ShowWindow` dispatches messages, so it must not run while
                    // the App is borrowed inside this close handler.
                    win32::defer(cx, move || win32::hide(hwnd));
                }
                // `false` vetoes the close: the engine keeps running.
                !hide
            });
        })
        .ok();

    // ------------------------------------------------------------------
    // Runtime loops
    // ------------------------------------------------------------------
    let weak = controller.downgrade();
    crate::runtime::stats::start(weak.clone(), Arc::clone(&state), cx);
    crate::runtime::foreground::start(weak.clone(), Arc::clone(&state), cx);
    crate::runtime::eco::start(weak.clone(), Arc::clone(&state), cx);
    crate::runtime::tray::spawn_hotkeys(weak.clone(), cx);
    crate::runtime::gamepad::start(&controller, cx);
    crate::runtime::tray::spawn_tray(weak.clone(), tray_actions, cx);
    crate::runtime::tray::spawn_show_requests(weak, instance, cx);

    cx.set_global(TrayHolder(tray));

    // Shut the encoder down on *every* exit path, not just the Quit button:
    // the OS close button, Alt+F4 and the tray's Quit all end here. This
    // replaces Tauri's `RunEvent::ExitRequested` handler.
    let state_for_quit = Arc::clone(&state);
    cx.on_app_quit(move |_cx| {
        state_for_quit.quit();
        async {}
    })
    .detach();

    // ------------------------------------------------------------------
    // Launch behaviour
    // ------------------------------------------------------------------
    dispatch(&controller, cx, |controller| controller.arm_at_launch()).detach();
    prune_old_clips(state, cx);
}

/// Deletes clips older than the user wants to keep, off the UI thread.
fn prune_old_clips(state: Arc<AppState>, cx: &mut App) {
    let days = state.settings_snapshot().auto_cleanup_days;
    if days == 0 {
        return;
    }
    cx.background_spawn(async move {
        match state.cleanup_old_clips(days) {
            Ok(0) => {}
            Ok(n) => log::info!("[yascreenclipper] pruned {n} clips older than {days} days"),
            Err(e) => log::warn!("[yascreenclipper] old clips were not pruned: {e}"),
        }
    })
    .detach();
}

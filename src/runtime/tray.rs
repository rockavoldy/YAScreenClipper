//! Tray + hotkey drains.
//!
//! Both producers push onto `std::sync::mpsc` channels from the Win32 thread
//! (`tray-icon`'s window proc and `global-hotkey`'s `WM_HOTKEY` handler), and
//! these tasks poll them. A blocking `recv()` would be simpler but would pin a
//! GPUI executor slot forever; a short sleep is the least surprising trade.
//!
//! Everything is handed to the controller. Nothing here blocks.

use std::sync::mpsc::Receiver;
use std::time::Duration;

use gpui_kit::WeakEntity;

use crate::controller::{Controller, Intent};
use crate::platform::tray::TrayAction;
use crate::runtime::driver::dispatch_weak;

/// Poll interval for both channels. 50 ms is imperceptible for a hotkey and
/// costs nothing measurable.
pub const POLL: Duration = Duration::from_millis(50);

/// A relaunch is rare and takes far longer than this by itself.
const SHOW_POLL: Duration = Duration::from_millis(200);

/// Drains [`TrayAction`]s into the controller.
pub fn spawn_tray(
    controller: WeakEntity<Controller>,
    tray: Receiver<TrayAction>,
    cx: &mut gpui_kit::App,
) {
    cx.spawn(async move |cx| {
        loop {
            while let Ok(action) = tray.try_recv() {
                let intent = match action {
                    TrayAction::SaveReplay => Intent::TraySaveReplay,
                    TrayAction::SaveLast30 => Intent::TraySaveLast30,
                    TrayAction::ToggleArm => Intent::ToggleArm,
                    TrayAction::ShowWindow => Intent::ShowWindow,
                    TrayAction::OpenClipsFolder => Intent::OpenClipsFolder,
                    TrayAction::Quit => Intent::Quit,
                };
                match dispatch_weak(&controller, cx, |c| c.handle(intent)) {
                    Some(task) => task.detach(),
                    None => return,
                }
            }
            cx.background_executor().timer(POLL).await;
        }
    })
    .detach();
}

/// Shows the deck when a second launch asks for it. Also keeps the
/// single-instance claim alive for as long as the controller exists.
pub fn spawn_show_requests(
    controller: WeakEntity<Controller>,
    instance: crate::platform::instance::Instance,
    cx: &mut gpui_kit::App,
) {
    cx.spawn(async move |cx| {
        loop {
            if instance.take_show_request() {
                match dispatch_weak(&controller, cx, |c| c.handle(Intent::ShowWindow)) {
                    Some(task) => task.detach(),
                    None => return,
                }
            }
            cx.background_executor().timer(SHOW_POLL).await;
        }
    })
    .detach();
}

/// Drains global hotkey presses into the controller.
///
/// Only `Pressed` is acted on: `Released` also fires, and acting on both would
/// flush twice per keypress.
pub fn spawn_hotkeys(controller: WeakEntity<Controller>, cx: &mut gpui_kit::App) {
    cx.spawn(async move |cx| {
        loop {
            while let Ok(event) = global_hotkey::GlobalHotKeyEvent::receiver().try_recv() {
                if event.state != global_hotkey::HotKeyState::Pressed {
                    continue;
                }
                match dispatch_weak(&controller, cx, |c| c.on_hotkey(event.id)) {
                    Some(task) => task.detach(),
                    None => return,
                }
            }
            cx.background_executor().timer(POLL).await;
        }
    })
    .detach();
}

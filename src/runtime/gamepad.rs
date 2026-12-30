//! Gamepad button drain.
//!
//! `platform::gamepad` runs the `gilrs` backend on its own thread and pushes
//! every button press onto a channel. This task, like the tray and global-hotkey
//! drains, polls that channel briefly and hands the press to the controller.
//! Nothing blocks and nothing here touches the render path.

use std::time::Duration;

use gpui_kit::WeakEntity;

use crate::controller::Controller;
use crate::runtime::driver::dispatch_weak;

/// A little under one frame at 60 Hz: imperceptible for a hotkey, and cheap
/// enough that polling is cheaper than waking a blocking receiver.
pub const POLL: Duration = Duration::from_millis(16);

/// Drains gamepad presses into the controller, which either records the button
/// or fires what it is bound to.
pub fn start(controller: WeakEntity<Controller>, cx: &mut gpui_kit::App) {
    let buttons = crate::platform::gamepad::listen();
    cx.spawn(async move |cx| loop {
        loop {
            let button = match buttons.try_recv() {
                Ok(button) => button,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                // The backend thread is gone (no controller runtime, app
                // shutting down). There is nothing left to drain.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            };
            match dispatch_weak(&controller, cx, |c| c.on_gamepad_button(button)) {
                Some(task) => task.detach(),
                None => return,
            }
        }
        cx.background_executor().timer(POLL).await;
    })
    .detach();
}

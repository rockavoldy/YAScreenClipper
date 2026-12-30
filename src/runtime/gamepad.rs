//! Gamepad button drain.
//!
//! `platform::gamepad` runs the `gilrs` backend on its own thread and pushes
//! every button press onto a channel. This task, like the tray and global-hotkey
//! drains, polls that channel briefly and hands the press to the controller.
//! Nothing blocks and nothing here touches the render path.
//!
//! Both only exist while a hotkey is bound to a controller button or a new one
//! is being recorded. Most users have neither, and polling is not free.

use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use gpui_kit::{App, Entity, Task, WeakEntity};

use crate::controller::Controller;
use crate::platform::gamepad::Listener;
use crate::runtime::driver::dispatch_weak;

/// A little under one frame at 60 Hz: imperceptible for a hotkey, and cheap
/// enough that polling is cheaper than waking a blocking receiver.
pub const POLL: Duration = Duration::from_millis(16);

/// Starts and stops the drain as the controller needs it.
pub fn start(controller: &Entity<Controller>, cx: &mut App) {
    let mut running: Option<Task<()>> = None;
    let mut follow = move |controller: &Entity<Controller>, cx: &mut App| {
        let wanted = controller.read(cx).needs_gamepad();
        if wanted != running.is_some() {
            // Dropping the task drops its `Listener`, which stops the backend.
            running = wanted.then(|| drain(controller.downgrade(), cx));
        }
    };
    follow(controller, cx);
    cx.observe(controller, move |controller, cx| follow(&controller, cx))
        .detach();
}

/// Hands presses to the controller, which either records the button or fires
/// what it is bound to.
fn drain(controller: WeakEntity<Controller>, cx: &mut App) -> Task<()> {
    cx.spawn(async move |cx| {
        let listener = Listener::start();
        loop {
            loop {
                let button = match listener.try_recv() {
                    Ok(button) => button,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                };
                match dispatch_weak(&controller, cx, |c| c.on_gamepad_button(button)) {
                    Some(task) => task.detach(),
                    None => return,
                }
            }
            cx.background_executor().timer(POLL).await;
        }
    })
}

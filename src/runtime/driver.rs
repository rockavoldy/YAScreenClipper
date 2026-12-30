//! Connects the [`Controller`] to GPUI: asks it, then carries out what it
//! decided.
//!
//! Everything that reaches the controller goes through [`dispatch`], so there is
//! one place that knows which work belongs on the background executor, and which
//! Win32 calls must wait until no GPUI borrow is held.

use std::collections::VecDeque;
use std::path::PathBuf;

use gpui_kit::{App, AppContext as _, AsyncApp, Entity, Global, Task, WeakEntity};

use crate::controller::{Controller, Effect, Job};
use crate::platform::{notify, win32};

/// The deck's window handle, set once it is open. GPUI cannot hide, raise or
/// pin a window itself.
pub struct MainWindow(pub isize);

impl Global for MainWindow {}

/// Asks the controller for something and carries out the answer. The task ends
/// once everything that follows from it is done; detach it unless the caller
/// has to wait, because dropping it stops the work.
pub fn dispatch(
    controller: &Entity<Controller>,
    cx: &mut App,
    ask: impl FnOnce(&mut Controller) -> Vec<Effect>,
) -> Task<()> {
    let mut jobs = VecDeque::from(ask_and_perform(controller, cx, ask));
    let controller = controller.downgrade();
    cx.spawn(async move |cx| {
        while let Some(job) = jobs.pop_front() {
            let done = cx.background_spawn(async move { job.run() }).await;
            let Some(controller) = controller.upgrade() else {
                return;
            };
            jobs.extend(cx.update(|cx| ask_and_perform(&controller, cx, |c| c.finish(done))));
        }
    })
}

/// [`dispatch`] for the background loops, which must not keep the controller
/// alive. `None` means it is gone and the loop should end.
pub fn dispatch_weak(
    controller: &WeakEntity<Controller>,
    cx: &mut AsyncApp,
    ask: impl FnOnce(&mut Controller) -> Vec<Effect>,
) -> Option<Task<()>> {
    let controller = controller.upgrade()?;
    Some(cx.update(|cx| dispatch(&controller, cx, ask)))
}

/// Performs everything except the jobs, which it returns.
fn ask_and_perform(
    controller: &Entity<Controller>,
    cx: &mut App,
    ask: impl FnOnce(&mut Controller) -> Vec<Effect>,
) -> Vec<Job> {
    let effects = controller.update(cx, |controller, cx| {
        cx.notify();
        ask(controller)
    });
    let hwnd = cx.try_global::<MainWindow>().map_or(0, |window| window.0);
    let mut jobs = Vec::new();
    for effect in effects {
        match effect {
            Effect::Run(job) => jobs.push(job),
            Effect::ShowWindow => win32::defer(cx, move || {
                win32::set_visible(hwnd, true);
                win32::activate(hwnd);
            }),
            Effect::ActivateWindow => win32::defer(cx, move || win32::activate(hwnd)),
            Effect::SetTopmost(on) => win32::defer(cx, move || win32::set_topmost(hwnd, on)),
            Effect::OpenFolder(dir) => open_folder(controller.downgrade(), dir, cx),
            Effect::ToastSaved {
                file_name,
                duration_seconds,
                trigger,
            } => notify::clip_saved(&file_name, duration_seconds, trigger.as_str()),
            Effect::ToastSaveBlocked(message) => notify::save_blocked(&message),
            Effect::Quit => cx.quit(),
        }
    }
    jobs
}

fn open_folder(controller: WeakEntity<Controller>, dir: PathBuf, cx: &mut App) {
    cx.spawn(async move |cx| {
        let dir = cx
            .background_spawn(async move {
                // If this fails, opening it reports the problem.
                let _ = std::fs::create_dir_all(&dir);
                dir
            })
            .await;
        // `ShellExecuteW` pumps messages, so it runs here and not under a
        // borrow, see `win32::defer`.
        if let Err(e) = win32::shell_open(&dir, false) {
            controller
                .update(cx, |controller, cx| {
                    controller.folder_did_not_open(&e);
                    cx.notify();
                })
                .ok();
        }
    })
    .detach();
}

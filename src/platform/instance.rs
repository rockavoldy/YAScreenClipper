//! One running copy per user session.
//!
//! A second copy would start another recorder and compete for the hotkeys and
//! `settings.json`. It instead asks the first one to show its window, then
//! exits.
//!
//! Two named kernel objects do this: a mutex says that a copy is running, an
//! event carries the "show yourself" request. Windows removes both when the
//! process ends, even after a crash.

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};

/// `Local\` scopes both names to the user's session.
const RUNNING: &str = r"Local\YAScreenClipper.Running";
const SHOW: &str = r"Local\YAScreenClipper.Show";

/// Proof that this is the only copy. Both handles stay open until the process
/// ends, which is what keeps the claim valid.
pub struct Instance {
    show: HANDLE,
    _running: HANDLE,
}

impl Instance {
    /// Whether another launch asked for the window since the last call. Does
    /// not block.
    pub fn take_show_request(&self) -> bool {
        !self.show.is_null() && unsafe { WaitForSingleObject(self.show, 0) } == WAIT_OBJECT_0
    }
}

/// Claims the session. `None` means another copy is running and has been asked
/// to show itself, so the caller should exit.
pub fn claim() -> Option<Instance> {
    claim_as(RUNNING, SHOW)
}

fn claim_as(running_name: &str, show_name: &str) -> Option<Instance> {
    let running_name = wide(running_name);
    let show_name = wide(show_name);
    unsafe {
        // The event comes first, so whoever finds the mutex taken can always
        // signal. It resets itself when a wait sees it, and stays set until
        // then, so a request made while the first copy is still starting is not
        // lost.
        let show = CreateEventW(std::ptr::null(), 0, 0, show_name.as_ptr());
        let running = CreateMutexW(std::ptr::null(), 0, running_name.as_ptr());
        let status = GetLastError();
        let taken = if running.is_null() {
            // The other copy runs elevated, so its objects are off limits.
            status == ERROR_ACCESS_DENIED
        } else {
            status == ERROR_ALREADY_EXISTS
        };
        if !taken {
            if running.is_null() {
                log::warn!("[yascreenclipper] single-instance check failed (code {status})");
            }
            return Some(Instance {
                show,
                _running: running,
            });
        }

        // Only the process the user just launched may take the foreground, so
        // pass that right on before asking.
        AllowSetForegroundWindow(ASFW_ANY);
        if show.is_null() || SetEvent(show) == 0 {
            let text = wide(
                "YAScreenClipper is already running. Look for its icon in the notification area.",
            );
            let title = wide("YAScreenClipper");
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        None
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_claim_signals_the_first() {
        // Private names, so a running copy of the app is left alone.
        let running = format!(r"Local\YAScreenClipper.Test.Running.{}", std::process::id());
        let show = format!(r"Local\YAScreenClipper.Test.Show.{}", std::process::id());

        let first = claim_as(&running, &show).expect("nothing else uses these names");
        assert!(!first.take_show_request());

        assert!(claim_as(&running, &show).is_none());
        assert!(first.take_show_request());
        assert!(!first.take_show_request(), "one launch is one request");
    }
}

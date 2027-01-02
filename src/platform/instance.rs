//! One running copy per user session.
//!
//! A second copy would start another recorder and compete for the hotkeys and
//! `settings.json`. It instead asks the first one to show its window, then
//! exits.

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, MB_ICONINFORMATION, MB_OK, MessageBoxW,
    };

    const RUNNING: &str = r"Local\YAScreenClipper.Running";
    const SHOW: &str = r"Local\YAScreenClipper.Show";

    pub struct Instance {
        show: HANDLE,
        _running: HANDLE,
    }

    impl Instance {
        pub fn take_show_request(&self) -> bool {
            !self.show.is_null() && unsafe { WaitForSingleObject(self.show, 0) } == WAIT_OBJECT_0
        }
    }

    pub fn claim() -> Option<Instance> {
        claim_as(RUNNING, SHOW)
    }

    pub(super) fn claim_as(running_name: &str, show_name: &str) -> Option<Instance> {
        let running_name = wide(running_name);
        let show_name = wide(show_name);
        unsafe {
            let show = CreateEventW(std::ptr::null(), 0, 0, show_name.as_ptr());
            let running = CreateMutexW(std::ptr::null(), 0, running_name.as_ptr());
            let status = GetLastError();
            let taken = if running.is_null() {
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
}

#[cfg(unix)]
mod imp {
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    pub struct Instance {
        listener: Option<UnixListener>,
        socket_path: PathBuf,
    }

    impl Instance {
        pub fn take_show_request(&self) -> bool {
            let Some(listener) = &self.listener else {
                return false;
            };
            let mut requested = false;
            while let Ok((_stream, _)) = listener.accept() {
                requested = true;
            }
            requested
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }

    fn default_socket_path() -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .or_else(|| std::env::var_os("TMPDIR"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("yascreenclipper.sock")
    }

    pub fn claim() -> Option<Instance> {
        claim_at(default_socket_path())
    }

    pub(super) fn claim_at(socket_path: PathBuf) -> Option<Instance> {
        if socket_path.exists() {
            match UnixStream::connect(&socket_path) {
                Ok(mut stream) => {
                    let _ = stream.write_all(b"show");
                    return None;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::ConnectionRefused
                        || e.kind() == std::io::ErrorKind::NotFound =>
                {
                    // Stale socket left behind by a crash.
                    let _ = std::fs::remove_file(&socket_path);
                }
                Err(e) => {
                    log::warn!("[yascreenclipper] single-instance connect failed: {e}");
                    return None;
                }
            }
        }
        match UnixListener::bind(&socket_path) {
            Ok(listener) => {
                let _ = listener.set_nonblocking(true);
                Some(Instance {
                    listener: Some(listener),
                    socket_path,
                })
            }
            Err(e) => {
                log::warn!("[yascreenclipper] single-instance socket bind failed: {e}");
                Some(Instance {
                    listener: None,
                    socket_path,
                })
            }
        }
    }
}

pub use imp::{Instance, claim};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_claim_signals_the_first() {
        #[cfg(windows)]
        {
            let running = format!(r"Local\YAScreenClipper.Test.Running.{}", std::process::id());
            let show = format!(r"Local\YAScreenClipper.Test.Show.{}", std::process::id());

            let first = imp::claim_as(&running, &show).expect("nothing else uses these names");
            assert!(!first.take_show_request());

            assert!(imp::claim_as(&running, &show).is_none());
            assert!(first.take_show_request());
            assert!(!first.take_show_request(), "one launch is one request");
        }
        #[cfg(unix)]
        {
            let sock = std::path::PathBuf::from(format!(
                "/tmp/yascreenclipper-test-{}.sock",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&sock);

            let first = imp::claim_at(sock.clone()).expect("fresh socket");
            assert!(!first.take_show_request());

            assert!(imp::claim_at(sock).is_none());
            assert!(first.take_show_request());
            assert!(!first.take_show_request(), "one launch is one request");
        }
    }
}

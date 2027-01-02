//! Thin, Tauri-free Win32 layer for the window controls GPUI does not expose.
//!
//! Why this module exists at all: `gpui_kw::Window` has no
//! `set_always_on_top`, no `hide`/`show` and no `set_position`, and the
//! components' `TitleBar` owns minimise/maximise/drag itself. Everything the
//! deck needs beyond that is a handful of `user32`/`shell32` calls.
//!
//! **Handle discipline:** the capture engine is pinned to `windows 0.58`,
//! while this module and `tray-icon`/`global-hotkey` use `windows-sys 0.61`.
//! A typed `HWND` must never cross that boundary, so every function here takes
//! and returns a bare `isize`, starting with [`hwnd`]; nobody else holds a typed
//! handle.
//!
//! Everything here is best-effort: a failed `SetWindowDisplayAffinity` on
//! Windows 10 pre-2004 must not abort an otherwise healthy save.

use gpui_kit::{App, Window};

/// Runs an HWND operation once the current gpui update has finished.
///
/// `ShowWindow`, `SetForegroundWindow`, `SetWindowPos` and `ShellExecuteW`
/// dispatch window messages synchronously — `WM_NCHITTEST` among them. Called
/// from inside an entity update they re-enter GPUI's window procedure while the
/// `App` is mutably borrowed, which logs
/// `RefCell already borrowed: attempted mutable App borrow` and breaks titlebar
/// hit-testing for that message. A spawned task runs between message
/// dispatches, where no borrow is held, so handle work goes through here.
///
/// `App::defer` is *not* a substitute: deferred callbacks run inside
/// `App::flush_effects`, still under the borrow.
pub fn defer(cx: &App, f: impl FnOnce() + 'static) {
    cx.spawn(async move |_cx| f()).detach();
}

/// The native handle behind a window. On Windows this is `HWND`, on macOS the
/// `NSView` pointer backing the `NSWindow`.
pub fn hwnd(window: &Window) -> Option<isize> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            #[cfg(windows)]
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
            #[cfg(target_os = "macos")]
            RawWindowHandle::AppKit(handle) => Some(handle.ns_view.as_ptr() as isize),
            _ => None,
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
        None
    }
}

/// Applies (or clears) always-on-top.
pub fn set_topmost(hwnd: isize, topmost: bool) {
    if hwnd == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        };
        let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
        unsafe {
            SetWindowPos(
                hwnd as _,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        crate::platform::macos::ysc_window_set_topmost(hwnd as _, i32::from(topmost));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = topmost;
}

/// Hides the deck without destroying it.
pub fn hide(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
        unsafe {
            ShowWindow(hwnd as _, SW_HIDE);
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        crate::platform::macos::ysc_window_hide(hwnd as _);
    }
}

/// Shows the deck, if it was hidden or minimised, and brings it to the front.
pub fn show(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        unsafe {
            let command = if IsIconic(hwnd as _) != 0 { SW_RESTORE } else { SW_SHOW };
            ShowWindow(hwnd as _, command);
            SetForegroundWindow(hwnd as _);
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        crate::platform::macos::ysc_window_show(hwnd as _);
    }
}

/// Marks a window as excluded from screen capture where supported by the OS.
pub fn set_capture_excluded(hwnd: isize, excluded: bool) {
    if hwnd == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
        };
        unsafe {
            SetWindowDisplayAffinity(
                hwnd as _,
                if excluded {
                    WDA_EXCLUDEFROMCAPTURE
                } else {
                    WDA_NONE
                },
            );
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        crate::platform::macos::ysc_window_set_capture_excluded(hwnd as _, i32::from(excluded));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = excluded;
}

/// Opens a path or URL in its default application, or reveals it in the file manager.
pub fn shell_open(path: &std::path::Path, reveal: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }

        let mut file: Vec<u16>;
        let params: Vec<u16>;
        let verb = wide("open");

        if reveal {
            let target = if path.is_dir() {
                path.parent().unwrap_or(path).to_path_buf()
            } else {
                path.to_path_buf()
            };
            file = "explorer.exe".encode_utf16().chain(std::iter::once(0)).collect();
            params = format!("/select,\"{}\"", target.display())
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
        } else {
            file = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            params = Vec::new();
        }

        let params_ptr = if params.is_empty() {
            std::ptr::null()
        } else {
            params.as_ptr()
        };

        let code = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_mut_ptr(),
                params_ptr,
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if code as isize > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW failed (code {})", code as isize))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if reveal {
            cmd.arg("-R");
        }
        cmd.arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open failed: {e}"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let target = if reveal && !path.is_dir() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("xdg-open failed: {e}"))
    }
}

/// Puts one or more files on the clipboard as file references.
pub fn copy_files_to_clipboard(paths: &[std::path::PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("nothing to copy".into());
    }
    for p in paths {
        if !p.exists() {
            return Err(format!("clip not found: {}", p.display()));
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
        use windows_sys::Win32::System::Ole::CF_HDROP;
        use windows_sys::Win32::UI::Shell::DROPFILES;

        let mut wide: Vec<u16> = Vec::new();
        for p in paths {
            wide.extend(p.as_os_str().encode_wide());
            wide.push(0);
        }
        wide.push(0);

        let header = std::mem::size_of::<DROPFILES>();
        let total = header + wide.len() * 2;

        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err("OpenClipboard failed (another app is holding it)".into());
            }
            let result = (|| -> Result<(), String> {
                if EmptyClipboard() == 0 {
                    return Err("EmptyClipboard failed".into());
                }
                let hmem = GlobalAlloc(GMEM_MOVEABLE, total);
                if hmem.is_null() {
                    return Err("GlobalAlloc failed".into());
                }
                let ptr = GlobalLock(hmem);
                if ptr.is_null() {
                    return Err("GlobalLock returned null".into());
                }
                std::ptr::write_bytes(ptr as *mut u8, 0, total);
                let df = ptr as *mut DROPFILES;
                (*df).pFiles = header as u32;
                (*df).fWide = 1;
                std::ptr::copy_nonoverlapping(
                    wide.as_ptr(),
                    (ptr as *mut u8).add(header) as *mut u16,
                    wide.len(),
                );
                GlobalUnlock(hmem);
                if SetClipboardData(CF_HDROP as u32, hmem as HANDLE).is_null() {
                    return Err("SetClipboardData failed".into());
                }
                Ok(())
            })();
            CloseClipboard();
            result
        }
    }
    #[cfg(target_os = "macos")]
    {
        let cstrings: Vec<std::ffi::CString> = paths
            .iter()
            .map(|p| crate::platform::macos::path_cstr(p))
            .collect::<Result<Vec<_>, _>>()?;
        let ptrs: Vec<*const std::ffi::c_char> = cstrings.iter().map(|s| s.as_ptr()).collect();
        let mut err = [0 as std::ffi::c_char; 256];
        let rc = unsafe {
            crate::platform::macos::ysc_copy_files_to_clipboard(
                ptrs.as_ptr(),
                ptrs.len(),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(crate::platform::macos::cstr_buf(&err))
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        use std::io::Write;
        let payload = paths
            .iter()
            .map(|p| format!("file://{}\n", p.display()))
            .collect::<String>();
        let (prog, args): (&str, &[&str]) = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            ("wl-copy", &["--type", "text/uri-list"])
        } else {
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"])
        };
        let mut child = std::process::Command::new(prog)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("{prog} failed: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(payload.as_bytes())
                .map_err(|e| format!("{prog} write failed: {e}"))?;
        }
        let status = child.wait().map_err(|e| format!("{prog} wait failed: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{prog} exited with {status}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_rejects_an_empty_selection() {
        // The Windows path returns early too; a 0-file drop is always a bug.
        assert!(copy_files_to_clipboard(&[]).is_err());
    }

    #[test]
    fn clipboard_reports_a_missing_file() {
        let missing = std::path::PathBuf::from("/definitely/not/here/clip.mp4");
        let err = copy_files_to_clipboard(&[missing]).unwrap_err();
        assert!(err.contains("clip not found"), "unexpected error: {err}");
    }

    #[test]
    fn zero_handles_are_ignored_by_every_window_control() {
        // Guards the "HWND not captured yet" path: the first frame may render
        // before `window_handle()` was read, and none of these may panic.
        set_topmost(0, true);
        hide(0);
        show(0);
        set_capture_excluded(0, true);
    }
}

//! What the focused window is: its executable, and whether it fills its monitor.
//!
//! Deciding whether that makes it a game is [`crate::policy::game`]'s job.
//!
//! Everything here is safe on the main thread. In particular nothing reads the
//! window title: `GetWindowTextW` sends a message to the other process and
//! blocks while a hung app ignores it.

/// The focused app, as far as Windows will tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundApp {
    /// Lowercase executable name, e.g. "cs2.exe".
    pub exe: String,
    /// Whether the window covers its whole monitor without a title bar, like
    /// fullscreen and borderless games do. `None` if it could not be measured.
    pub fills_monitor: Option<bool>,
}

/// Best-effort. Returns `None` only when nothing can be focused (lock screen,
/// UAC secure desktop) or the query genuinely fails — never as the normal
/// answer for a running game, see [`exe_name_for_pid`].
pub fn foreground_app() -> Option<ForegroundApp> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let hwnd = unsafe { GetForegroundWindow() };
    Some(ForegroundApp {
        exe: exe_name_for_window(hwnd)?,
        fills_monitor: window_fills_monitor(hwnd),
    })
}

/// Lowercase exe name of the foreground process, if any.
pub fn foreground_exe() -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    exe_name_for_window(unsafe { GetForegroundWindow() })
}

fn exe_name_for_window(hwnd: windows::Win32::Foundation::HWND) -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    if hwnd.is_invalid() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    exe_name_for_pid(pid)
}

fn window_fills_monitor(hwnd: windows::Win32::Foundation::HWND) -> Option<bool> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, GetWindowRect, IsZoomed, GWL_STYLE, WS_CAPTION,
    };
    unsafe {
        let mut window = RECT::default();
        GetWindowRect(hwnd, &mut window).ok()?;
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        // With an auto-hidden taskbar an ordinary maximised window also covers
        // the monitor. Its title bar gives it away.
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let has_title_bar = style & WS_CAPTION.0 == WS_CAPTION.0;
        let maximised_normally = has_title_bar && IsZoomed(hwnd).as_bool();
        Some(covers(&window, &info.rcMonitor) && !maximised_normally)
    }
}

fn covers(
    window: &windows::Win32::Foundation::RECT,
    monitor: &windows::Win32::Foundation::RECT,
) -> bool {
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// Resolves the (lowercase) executable name for a PID.
///
/// Primary path: a `CreateToolhelp32Snapshot` process list. Snapshotting does
/// **not** open the target process, so it works for elevated games and
/// anti-cheat-protected processes that deny `OpenProcess` from a non-elevated
/// YAScreenClipper — the classic reason a game was never detected (and, before the
/// privacy-mode fix, why the deck showed "no game focused" mid-match). Falls
/// back to `OpenProcess` + `QueryFullProcessImageNameW` if the snapshot fails.
fn exe_name_for_pid(pid: u32) -> Option<String> {
    unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        if let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut name: Option<String> = None;
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    if entry.th32ProcessID == pid {
                        let raw = &entry.szExeFile;
                        let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
                        name = Some(String::from_utf16_lossy(&raw[..len]));
                        break;
                    }
                    if !Process32NextW(snapshot, &mut entry).is_ok() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
            if let Some(n) = name {
                let trimmed = n.trim().to_ascii_lowercase();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
    }

    // Fallback: classic handle-based path query.
    unsafe {
        use windows::core::PWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let query = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if query.is_err() {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = path.rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
        if exe.is_empty() {
            None
        } else {
            Some(exe)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::covers;
    use windows::Win32::Foundation::RECT;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn only_a_window_over_the_whole_monitor_covers_it() {
        // A second monitor, left of the primary one.
        let monitor = rect(-1920, 0, 0, 1080);
        assert!(covers(&rect(-1920, 0, 0, 1080), &monitor));
        // Some borderless games overshoot by a pixel.
        assert!(covers(&rect(-1921, -1, 1, 1081), &monitor));
        // Maximised above the taskbar.
        assert!(!covers(&rect(-1928, -8, 8, 1040), &monitor));
        // The right size, on the wrong monitor.
        assert!(!covers(&rect(0, 0, 1920, 1080), &monitor));
    }
}

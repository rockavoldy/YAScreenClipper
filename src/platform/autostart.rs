//! Launch-at-startup through the per-user Run key.
//!
//! Two-way reconciliation, deliberately: the `launch_at_startup` *setting* and
//! the *registry state* are compared at startup and the setting wins, so a
//! corrupt `settings.json` can never leave an unwanted autostart behind, and a
//! user who removed the entry by hand gets it back if the setting says so.
//!
//! The value name matches what `tauri-plugin-autostart` wrote, so an existing
//! install keeps its Run entry across the migration instead of accumulating a
//! second one. An entry with an older command line is updated.

/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Registry value name. This is the *value*, not the key path, and it is
/// what the old Tauri plugin wrote.
pub const VALUE_NAME: &str = "YAScreenClipper";

/// Passed by the Run entry, so that signing in does not open a window.
pub const HIDDEN_FLAG: &str = "--hidden";

/// The exact command line the Run entry should hold. Quoted because the
/// install path may contain spaces.
pub fn launch_command(exe: &std::path::Path) -> String {
    format!("\"{}\" {HIDDEN_FLAG}", exe.display())
}

/// Whether this process was started by the Run entry.
pub fn started_hidden() -> bool {
    std::env::args_os().any(|arg| arg == HIDDEN_FLAG)
}

/// Reads the current autostart entry, if any.
pub fn current() -> Option<String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
        };

        let subkey = wide(RUN_KEY);
        let value = wide(VALUE_NAME);
        let mut hkey = std::ptr::null_mut();
        unsafe {
            let status = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            );
            if status != 0 {
                return None;
            }
            let mut kind = 0u32;
            let mut len = 0u32;
            let status = RegQueryValueExW(
                hkey,
                value.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut len,
            );
            if status != 0 || kind != REG_SZ || len == 0 {
                RegCloseKey(hkey);
                return None;
            }
            let mut buf = vec![0u8; len as usize];
            let status = RegQueryValueExW(
                hkey,
                value.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr(),
                &mut len,
            );
            RegCloseKey(hkey);
            if status != 0 {
                return None;
            }
            let units: Vec<u16> = buf
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&unit| u16::from_le_bytes(unit))
                .take_while(|&c| c != 0)
                .collect();
            Some(String::from_utf16_lossy(&units))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let path = macos_plist_path()?;
        std::fs::read_to_string(path).ok()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let path = linux_desktop_path()?;
        std::fs::read_to_string(path).ok()
    }
}

/// Writes or removes the autostart entry. `Some(path)` enables, `None` disables.
pub fn set(exe: Option<&std::path::Path>) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
            RegSetValueExW,
        };

        let subkey = wide(RUN_KEY);
        let value = wide(VALUE_NAME);
        let mut hkey = std::ptr::null_mut();
        unsafe {
            let status = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            );
            if status != 0 {
                return Err(format!("could not open the Run key (code {status})"));
            }
            let result = match exe {
                Some(path) => {
                    let data = wide(&launch_command(path));
                    let bytes = std::slice::from_raw_parts(
                        data.as_ptr() as *const u8,
                        data.len() * std::mem::size_of::<u16>(),
                    );
                    let status = RegSetValueExW(
                        hkey,
                        value.as_ptr(),
                        0,
                        REG_SZ,
                        bytes.as_ptr(),
                        bytes.len() as u32,
                    );
                    if status == 0 {
                        Ok(())
                    } else {
                        Err(format!("could not write the Run entry (code {status})"))
                    }
                }
                None => {
                    let status = RegDeleteValueW(hkey, value.as_ptr());
                    if status == 0 || status == 2 {
                        Ok(())
                    } else {
                        Err(format!("could not remove the Run entry (code {status})"))
                    }
                }
            };
            RegCloseKey(hkey);
            result
        }
    }
    #[cfg(target_os = "macos")]
    {
        let plist_path = macos_plist_path().ok_or("HOME is not set")?;
        match exe {
            Some(path) => {
                if let Some(parent) = plist_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let plist = macos_plist_contents(path);
                crate::atomic_file::write(&plist_path, plist.as_bytes()).map_err(|e| e.to_string())
            }
            None => match std::fs::remove_file(&plist_path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            },
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let desktop_path = linux_desktop_path().ok_or("HOME/XDG_CONFIG_HOME is not set")?;
        match exe {
            Some(path) => {
                if let Some(parent) = desktop_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let desktop = linux_desktop_contents(path);
                crate::atomic_file::write(&desktop_path, desktop.as_bytes())
                    .map_err(|e| e.to_string())
            }
            None => match std::fs::remove_file(&desktop_path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            },
        }
    }
}

/// Turns launch-at-startup on or off for this executable.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        set(std::env::current_exe().ok().as_deref())
            .map_err(|e| format!("could not enable launch at startup: {e}"))
    } else {
        set(None).map_err(|e| format!("could not disable launch at startup: {e}"))
    }
}

/// Brings the autostart entry in line with the persisted setting.
pub fn reconcile(enabled: bool) {
    let exe = std::env::current_exe().ok();
    let desired = if enabled { exe.as_deref() } else { None };

    if let (Some(path), Some(existing)) = (desired, current()) {
        #[cfg(windows)]
        if existing == launch_command(path) {
            return;
        }
        #[cfg(target_os = "macos")]
        if existing == macos_plist_contents(path) {
            return;
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        if existing == linux_desktop_contents(path) {
            return;
        }
    } else if desired.is_none() && current().is_none() {
        return;
    }

    if let Err(e) = set(desired) {
        log::warn!("[yascreenclipper] autostart reconcile failed: {e}");
    }
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        std::path::PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join("dev.akmd.yascreenclipper.plist"),
    )
}

#[cfg(target_os = "macos")]
fn macos_plist_contents(exe: &std::path::Path) -> String {
    let escaped = exe
        .to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>Label</key><string>dev.akmd.yascreenclipper</string>\n\
         <key>ProgramArguments</key><array><string>{escaped}</string><string>{HIDDEN_FLAG}</string></array>\n\
         <key>RunAtLoad</key><true/>\n\
         </dict></plist>\n"
    )
}

#[cfg(not(any(windows, target_os = "macos")))]
fn linux_desktop_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("yascreenclipper.desktop"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn linux_desktop_contents(exe: &std::path::Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=YAScreenClipper\n\
         Exec={} {HIDDEN_FLAG}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        launch_command(exe)
            .strip_suffix(&format!(" {HIDDEN_FLAG}"))
            .unwrap_or("")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_command_is_quoted_for_spaces() {
        let exe = std::path::Path::new(r"C:\Program Files\YAScreenClipper\yascreenclipper.exe");
        assert_eq!(
            launch_command(exe),
            "\"C:\\Program Files\\YAScreenClipper\\yascreenclipper.exe\" --hidden"
        );
    }
}

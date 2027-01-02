//! The chime after a save.
//!
//! Windows hides toasts during a fullscreen game, so this may be the only sign
//! that `Alt+C` worked.

/// Plays the platform's default notification sound asynchronously.
pub fn clip_saved() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};

        let sound = windows_sys::w!("Notification.Default");
        let flags = SND_ALIAS | SND_ASYNC | SND_NODEFAULT;
        if unsafe { PlaySoundW(sound, std::ptr::null_mut(), flags) } == 0 {
            log::debug!("[yascreenclipper] no save sound played");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("afplay")
            .arg("/System/Library/Sounds/Glass.aiff")
            .spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let ok = std::process::Command::new("pw-play")
            .arg("/usr/share/sounds/freedesktop/stereo/complete.oga")
            .spawn()
            .is_ok();
        if !ok {
            let _ = std::process::Command::new("paplay")
                .arg("/usr/share/sounds/freedesktop/stereo/complete.oga")
                .spawn();
        }
    }
}

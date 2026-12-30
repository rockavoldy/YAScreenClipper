//! The chime after a save.
//!
//! Windows hides toasts during a fullscreen game, so this may be the only sign
//! that `Alt+C` worked.

/// Plays the user's own Windows notification sound, and returns before it ends.
pub fn clip_saved() {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};

    let sound = windows_sys::w!("Notification.Default");
    let flags = SND_ALIAS | SND_ASYNC | SND_NODEFAULT;
    if unsafe { PlaySoundW(sound, std::ptr::null_mut(), flags) } == 0 {
        // Also what happens when they turned that sound off.
        log::debug!("[yascreenclipper] no save sound played");
    }
}

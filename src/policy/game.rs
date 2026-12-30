//! Is the focused app a game?
//!
//! The one answer used by the privacy gate, the check that blocks saves in
//! privacy mode, auto-save on game exit, and per-game folders. Whether it is
//! safe to raise our own window is a different question with its own rule, see
//! [`crate::state::safe_to_raise`].
//!
//! In order: the desktop and YAScreenClipper are never games, then the user's
//! own choice, then a list of common non-games, then whether the window fills
//! its monitor.

use crate::foreground::ForegroundApp;
use crate::settings::GameOverride;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    Game,
    NotGame,
    /// Windows would not tell us enough. Not the same as "not a game": the
    /// user may well be in one.
    Unknown,
}

impl AppKind {
    /// Whether privacy mode pauses for this app and refuses to save.
    ///
    /// Not for [`AppKind::Unknown`]: `Alt+C` doing nothing in a game we failed
    /// to detect is worse than a rare unidentified frame.
    pub fn pauses_privacy_mode(self) -> bool {
        self == AppKind::NotGame
    }

    /// Whether auto-save and per-game folders treat it as a game. They need a
    /// positive answer, because both act on it.
    pub fn is_game(self) -> bool {
        self == AppKind::Game
    }
}

/// What a classification rests on, so the settings page can say why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// Nothing could be read about the focused window.
    NoAnswer,
    /// The desktop or YAScreenClipper.
    Shell,
    UserChoice { is_game: bool },
    KnownNonGame,
    FillsMonitor,
    Windowed,
}

impl Basis {
    pub fn kind(self) -> AppKind {
        match self {
            Basis::UserChoice { is_game: true } | Basis::FillsMonitor => AppKind::Game,
            Basis::UserChoice { is_game: false }
            | Basis::Shell
            | Basis::KnownNonGame
            | Basis::Windowed => AppKind::NotGame,
            Basis::NoAnswer => AppKind::Unknown,
        }
    }
}

pub fn classify(app: Option<&ForegroundApp>, overrides: &[GameOverride]) -> AppKind {
    basis(app, overrides).kind()
}

pub fn basis(app: Option<&ForegroundApp>, overrides: &[GameOverride]) -> Basis {
    let Some(app) = app else {
        return Basis::NoAnswer;
    };
    if is_shell(&app.exe) {
        return Basis::Shell;
    }
    if let Some(choice) = user_choice(&app.exe, overrides) {
        return Basis::UserChoice { is_game: choice };
    }
    if is_known_non_game(&app.exe) {
        return Basis::KnownNonGame;
    }
    match app.fills_monitor {
        Some(true) => Basis::FillsMonitor,
        Some(false) => Basis::Windowed,
        None => Basis::NoAnswer,
    }
}

/// The desktop and our own window. Never a game, whatever the user picked.
pub fn is_shell(exe: &str) -> bool {
    let exe = exe.to_ascii_lowercase();
    exe == "explorer.exe" || exe.starts_with("yascreenclipper")
}

/// How many recently focused apps are kept for the settings page.
const RECENT_APPS: usize = 5;

/// Puts `app` at the front of the recent list. The desktop and our own window
/// are left out: they can never be games.
pub fn remember_app(recent: &mut Vec<ForegroundApp>, app: ForegroundApp) {
    if is_shell(&app.exe) {
        return;
    }
    recent.retain(|a| a.exe != app.exe);
    recent.insert(0, app);
    recent.truncate(RECENT_APPS);
}

/// What the user picked for `exe`, if anything.
pub fn user_choice(exe: &str, overrides: &[GameOverride]) -> Option<bool> {
    overrides
        .iter()
        .find(|o| o.exe_name.eq_ignore_ascii_case(exe))
        .map(|o| o.is_game)
}

fn is_known_non_game(exe: &str) -> bool {
    let exe = exe.to_ascii_lowercase();
    let name = exe.strip_suffix(".exe").unwrap_or(&exe);
    KNOWN_NON_GAMES.contains(&name)
}

/// Apps that are often fullscreen, or focused next to a game, but never are
/// one. Without `.exe`.
///
/// `applicationframehost` is missing on purpose: it owns the window of every
/// Store app, games included, so only the window size can tell those apart.
const KNOWN_NON_GAMES: &[&str] = &[
    // Browsers
    "arc", "brave", "chrome", "chromium", "firefox", "floorp", "iexplore", "librewolf",
    "msedge", "opera", "thorium", "vivaldi", "waterfox", "zen",
    // Chat, mail and meetings
    "discord", "discordcanary", "discordptb", "element", "ms-teams", "olk", "outlook",
    "signal", "skype", "slack", "teams", "telegram", "thunderbird", "viber", "whatsapp",
    "whatsapp.root", "zoom",
    // Media
    "foobar2000", "mpc-be64", "mpc-hc64", "mpv", "musicbee", "plex", "potplayermini64",
    "spotify", "stremio", "tidal", "vlc", "wmplayer",
    // Launchers
    "battle.net", "eadesktop", "epicgameslauncher", "galaxyclient",
    "playnite.desktopapp", "playnite.fullscreenapp", "riotclientservices",
    "riotclientux", "rockstarlauncher", "steam", "steamwebhelper", "ubisoftconnect", "upc",
    "xboxpcapp",
    // Recording and streaming
    "obs32", "obs64", "sharex", "snippingtool", "streamlabs obs", "streamlabs desktop",
    // Editors, office and creative
    "acrobat", "acrord32", "blender", "claude", "code", "code - insiders", "cursor",
    "devenv", "excel", "figma", "idea64", "notepad", "notepad++", "notion", "obsidian",
    "onenote", "photoshop", "powerpnt", "pycharm64", "resolve", "rider64",
    "sublime_text", "webstorm64", "windsurf", "winword", "zed",
    // Terminals and Windows itself
    "alacritty", "cmd", "conhost", "lockapp", "logonui", "mmc", "mstsc", "powershell",
    "pwsh", "regedit", "searchhost", "shellexperiencehost", "startmenuexperiencehost",
    "systemsettings", "taskmgr", "wezterm-gui", "windowsterminal",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn app(exe: &str, fills_monitor: Option<bool>) -> ForegroundApp {
        ForegroundApp {
            exe: exe.into(),
            fills_monitor,
        }
    }

    fn choice(exe: &str, is_game: bool) -> GameOverride {
        GameOverride {
            exe_name: exe.into(),
            is_game,
        }
    }

    #[test]
    fn each_kind_of_app_gets_the_right_treatment() {
        // (what, app, pauses privacy mode, counts as a game)
        let cases = [
            ("browser window", Some(app("chrome.exe", Some(false))), true, false),
            ("fullscreen video", Some(app("chrome.exe", Some(true))), true, false),
            ("borderless game", Some(app("cs2.exe", Some(true))), false, true),
            // The name is readable through the process snapshot; the window
            // size is too, even when the game runs as administrator.
            ("elevated game", Some(app("valorant.exe", Some(true))), false, true),
            ("window size unknown", Some(app("cs2.exe", None)), false, false),
            ("failed query", None, false, false),
            ("windowed app", Some(app("mytool.exe", Some(false))), true, false),
            ("desktop", Some(app("explorer.exe", Some(true))), true, false),
            ("ourselves", Some(app("yascreenclipper.exe", Some(false))), true, false),
            ("store game", Some(app("applicationframehost.exe", Some(true))), false, true),
        ];
        for (what, app, pauses, game) in cases {
            let kind = classify(app.as_ref(), &[]);
            assert_eq!(kind.pauses_privacy_mode(), pauses, "{what}");
            assert_eq!(kind.is_game(), game, "{what}");
        }
    }

    #[test]
    fn the_users_choice_beats_every_guess() {
        let overrides = [choice("chrome.exe", true), choice("cs2.exe", false)];
        let kind = |exe, fills| classify(Some(&app(exe, fills)), &overrides);
        assert_eq!(kind("chrome.exe", Some(false)), AppKind::Game);
        assert_eq!(kind("cs2.exe", Some(true)), AppKind::NotGame);
        // It also settles an app whose window could not be measured.
        assert_eq!(kind("CS2.EXE", None), AppKind::NotGame);
        assert_eq!(kind("elden.exe", Some(true)), AppKind::Game);
    }

    #[test]
    fn the_desktop_and_the_app_itself_cannot_be_turned_into_games() {
        let overrides = [
            choice("explorer.exe", true),
            choice("yascreenclipper.exe", true),
        ];
        for exe in ["explorer.exe", "EXPLORER.EXE", "yascreenclipper.exe"] {
            assert_eq!(
                basis(Some(&app(exe, Some(true))), &overrides),
                Basis::Shell,
                "{exe}"
            );
        }
        // A name that only starts like the desktop's is some other app.
        assert_eq!(
            classify(Some(&app("explorer-quest.exe", Some(true))), &[]),
            AppKind::Game
        );
    }

    #[test]
    fn the_non_game_list_is_usable() {
        for name in KNOWN_NON_GAMES {
            assert_eq!(*name, name.to_ascii_lowercase(), "matched in lowercase");
            assert!(!name.ends_with(".exe"), "{name}: listed without .exe");
        }
        let unique: std::collections::HashSet<_> = KNOWN_NON_GAMES.iter().collect();
        assert_eq!(unique.len(), KNOWN_NON_GAMES.len(), "listed twice");
    }

    #[test]
    fn recent_apps_are_newest_first_without_repeats_or_the_desktop() {
        let mut recent = Vec::new();
        for exe in ["a.exe", "b.exe", "explorer.exe", "a.exe", "yascreenclipper.exe"] {
            remember_app(&mut recent, app(exe, None));
        }
        let names: Vec<_> = recent.iter().map(|a| a.exe.as_str()).collect();
        assert_eq!(names, ["a.exe", "b.exe"]);

        for i in 0..20 {
            remember_app(&mut recent, app(&format!("{i}.exe"), None));
        }
        assert_eq!(recent.len(), RECENT_APPS);
        assert_eq!(recent[0].exe, "19.exe");
    }
}

//! Which clips are favourites.
//!
//! An earlier version had a clip library, and kept its favourites and tags in
//! `clip_meta.json`, keyed by the absolute clip path. The library is gone, but
//! the favourites in that file still protect clips from automatic clean-up. The
//! app only reads it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
struct StoreFile {
    #[serde(default)]
    entries: HashMap<String, ClipMetaEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct ClipMetaEntry {
    #[serde(default)]
    favorite: bool,
}

pub struct ClipMetaStore {
    /// Lowercase file names of all favourites, or why they are unknown.
    favorites: Result<HashSet<String>, String>,
}

impl ClipMetaStore {
    pub fn load() -> Self {
        Self::load_from(store_path())
    }

    pub fn load_from(path: PathBuf) -> Self {
        let parsed = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice::<StoreFile>(&raw).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(StoreFile::default()),
            Err(e) => Err(e.to_string()),
        };
        let favorites = parsed
            .map(|file| favorite_file_names(&file))
            .map_err(|e| format!("{} could not be read: {e}", path.display()));
        if let Err(e) = &favorites {
            log::warn!("[yascreenclipper] {e}");
        }
        Self { favorites }
    }

    /// Whether the user marked this clip, or an error if that is unknown.
    pub fn is_favorite(&self, clip: &Path) -> Result<bool, String> {
        let favorites = self.favorites.as_ref().map_err(Clone::clone)?;
        Ok(clip
            .file_name()
            .is_some_and(|name| favorites.contains(&name.to_string_lossy().to_lowercase())))
    }
}

/// Names rather than full paths: generated names are unique to the second, and a
/// favourite must stay protected after its folder was moved.
fn favorite_file_names(file: &StoreFile) -> HashSet<String> {
    file.entries
        .iter()
        .filter(|(_, entry)| entry.favorite)
        .filter_map(|(path, _)| Path::new(path).file_name())
        .map(|name| name.to_string_lossy().to_lowercase())
        .collect()
}

fn store_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("YAScreenClipper").join("clip_meta.json");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("YAScreenClipper")
                .join("clip_meta.json");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("yascreenclipper").join("clip_meta.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("yascreenclipper")
                .join("clip_meta.json");
        }
    }
    std::env::temp_dir().join("YAScreenClipper").join("clip_meta.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store read from a throwaway file, never the real `clip_meta.json`.
    fn store(tag: &str, json: Option<&str>) -> ClipMetaStore {
        let path = std::env::temp_dir().join(format!(
            "yascreenclipper-meta-{}-{tag}.json",
            std::process::id()
        ));
        match json {
            Some(json) => std::fs::write(&path, json).unwrap(),
            None => assert!(!path.exists()),
        }
        ClipMetaStore::load_from(path)
    }

    #[test]
    fn favourites_are_found_by_name_wherever_the_clip_is_now() {
        let s = store(
            "names",
            Some(
                r#"{"entries": {
                    "/clips/cs2/Ace.mp4": {"favorite": true, "tags": ["clutch"]},
                    "/clips/plain.mp4": {"favorite": false},
                    "/clips/old-format.mp4": {}
                }}"#,
            ),
        );
        assert_eq!(s.is_favorite(Path::new("/clips/cs2/Ace.mp4")), Ok(true));
        assert_eq!(s.is_favorite(Path::new("/elsewhere/ace.MP4")), Ok(true));
        assert_eq!(s.is_favorite(Path::new("/clips/plain.mp4")), Ok(false));
        assert_eq!(s.is_favorite(Path::new("/clips/old-format.mp4")), Ok(false));
        assert_eq!(s.is_favorite(Path::new("/clips/unknown.mp4")), Ok(false));
    }

    #[test]
    fn a_missing_file_means_no_favourites() {
        let s = store("missing", None);
        assert_eq!(s.is_favorite(Path::new("/a.mp4")), Ok(false));
    }

    #[test]
    fn a_damaged_file_means_nobody_knows() {
        let s = store("damaged", Some(r#"{"entries": {"/a.mp4": {"favo"#));
        assert!(s.is_favorite(Path::new("/a.mp4")).is_err());
    }
}

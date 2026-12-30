//! Per-clip user metadata (favourites + custom tags).
//!
//! Clips are plain files on disk, so this data cannot live inside them. It is
//! kept in a tiny sidecar JSON in the YAScreenClipper app-data folder, keyed by the
//! absolute clip path, so it survives restarts and stays 100% local — no
//! cloud, no account, no telemetry. The gallery scan merges it on every
//! refresh and prunes entries whose clip has been deleted.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::media::library::ClipMetadata;

/// User metadata for one clip. Both fields are `#[serde(default)]` so older
/// sidecar files (or entries written before a field existed) stay readable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClipMetaEntry {
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    entries: HashMap<String, ClipMetaEntry>,
}

const MAX_TAGS: usize = 12;
const MAX_TAG_LEN: usize = 24;

/// Shared tag cleaning used by both the single- and batch-tag paths: trim,
/// drop empties, cap length, dedupe, cap count.
fn clean_tags(tags: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tags.into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(|t| t.chars().take(MAX_TAG_LEN).collect::<String>())
        .filter(|t| seen.insert(t.clone()))
        .take(MAX_TAGS)
        .collect()
}

pub struct ClipMetaStore {
    path: PathBuf,
    entries: HashMap<String, ClipMetaEntry>,
    /// Why the existing file could not be read, if it could not. The favourites
    /// in it are then unknown, so nothing may overwrite it or delete clips
    /// based on it.
    unreadable: Option<String>,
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
        let (entries, unreadable) = match parsed {
            Ok(file) => (file.entries, None),
            Err(e) => {
                log::warn!("[yascreenclipper] {} is unreadable: {e}", path.display());
                (HashMap::new(), Some(e))
            }
        };
        Self {
            path,
            entries,
            unreadable,
        }
    }

    fn check_readable(&self) -> Result<(), String> {
        match &self.unreadable {
            Some(e) => Err(format!("{} could not be read: {e}", self.path.display())),
            None => Ok(()),
        }
    }

    /// Lowercase file names of all favourites, or an error if they are unknown.
    ///
    /// Names rather than full paths: generated names are unique to the second,
    /// and a favourite must stay protected after its folder was moved.
    pub fn favorite_file_names(&self) -> Result<std::collections::HashSet<String>, String> {
        self.check_readable()?;
        Ok(self
            .entries
            .iter()
            .filter(|(_, entry)| entry.favorite)
            .filter_map(|(path, _)| std::path::Path::new(path).file_name())
            .map(|name| name.to_string_lossy().to_lowercase())
            .collect())
    }

    fn save(&self) -> Result<(), String> {
        self.check_readable()?;
        let json = serde_json::to_string_pretty(&StoreFile {
            entries: self.entries.clone(),
        })
        .map_err(|e| e.to_string())?;
        crate::atomic_file::write(&self.path, json.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn get(&self, path: &str) -> ClipMetaEntry {
        self.entries.get(path).cloned().unwrap_or_default()
    }

    /// Marks a clip as favourite (or unmarks it). Persists immediately.
    pub fn set_favorite(&mut self, path: &str, favorite: bool) -> Result<ClipMetaEntry, String> {
        {
            let entry = self.entries.entry(path.to_string()).or_default();
            entry.favorite = favorite;
        }
        self.save()?;
        Ok(self.entries.get(path).cloned().unwrap_or_default())
    }

    /// Replaces the tag set of a clip. Tags are trimmed, deduplicated,
    /// length-capped and limited in count, then persisted immediately.
    pub fn set_tags(&mut self, path: &str, tags: Vec<String>) -> Result<ClipMetaEntry, String> {
        let cleaned = clean_tags(tags);
        {
            let entry = self.entries.entry(path.to_string()).or_default();
            entry.tags = cleaned;
        }
        self.save()?;
        Ok(self.entries.get(path).cloned().unwrap_or_default())
    }

    /// Stars / unstars many clips with a single persist. Returns how many
    /// entries actually changed value (batch library management).
    pub fn set_favorite_many(&mut self, paths: &[String], favorite: bool) -> u32 {
        let mut changed = 0u32;
        for p in paths {
            let entry = self.entries.entry(p.clone()).or_default();
            if entry.favorite != favorite {
                entry.favorite = favorite;
                changed += 1;
            }
        }
        let _ = self.save();
        changed
    }

    /// Appends one tag to many clips (dedup + caps, single persist). Returns
    /// how many clips actually gained the tag.
    pub fn add_tag_many(&mut self, paths: &[String], tag: &str) -> u32 {
        let cleaned = clean_tags(vec![tag.to_string()]);
        let Some(tag) = cleaned.into_iter().next() else {
            return 0;
        };
        let mut changed = 0u32;
        for p in paths {
            let entry = self.entries.entry(p.clone()).or_default();
            if entry.tags.len() >= MAX_TAGS || entry.tags.contains(&tag) {
                continue;
            }
            entry.tags.push(tag.clone());
            changed += 1;
        }
        let _ = self.save();
        changed
    }

    /// Removes one tag from many clips (single persist). Returns how many
    /// clips actually lost the tag.
    pub fn remove_tag_many(&mut self, paths: &[String], tag: &str) -> u32 {
        let mut changed = 0u32;
        for p in paths {
            if let Some(entry) = self.entries.get_mut(p) {
                let before = entry.tags.len();
                entry.tags.retain(|t| t != tag);
                if entry.tags.len() != before {
                    changed += 1;
                }
            }
        }
        let _ = self.save();
        changed
    }

    /// Moves an entry to a new key (used when a clip is renamed on disk) so
    /// favourites and tags survive renames.
    pub fn migrate(&mut self, old_path: &str, new_path: &str) {
        if let Some(entry) = self.entries.remove(old_path) {
            self.entries.insert(new_path.to_string(), entry);
            let _ = self.save();
        }
    }

    /// Applies stored metadata onto a scanned clip list (matched by absolute
    /// path) and prunes entries whose clip no longer exists on disk. Runs
    /// inside the gallery scan so the UI always gets one consistent snapshot.
    pub fn merge_into(&mut self, clips: &mut [ClipMetadata]) {
        let live: std::collections::HashSet<String> =
            clips.iter().map(|c| c.path.clone()).collect();
        let before = self.entries.len();
        self.entries.retain(|path, _| live.contains(path));
        let dirty = self.entries.len() != before;
        for clip in clips.iter_mut() {
            if let Some(e) = self.entries.get(&clip.path) {
                clip.favorite = e.favorite;
                clip.tags = e.tags.clone();
            }
        }
        if dirty {
            let _ = self.save();
        }
    }
}

fn store_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("YAScreenClipper").join("clip_meta.json");
        }
    }
    std::env::temp_dir().join("YAScreenClipper").join("clip_meta.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store backed by a throwaway temp file (never touches the real
    /// `clip_meta.json`). Unique per test so parallel runs never collide.
    fn store(tag: &str) -> ClipMetaStore {
        let dir = std::env::temp_dir().join(format!(
            "yascreenclipper-meta-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        ClipMetaStore {
            path: dir.join("clip_meta.json"),
            entries: HashMap::new(),
            unreadable: None,
        }
    }

    #[test]
    fn a_damaged_sidecar_is_never_overwritten() {
        let path = store("damaged").path;
        std::fs::write(&path, b"{\"entries\": {\"/a.mp4\": {\"favo").unwrap();
        let mut s = ClipMetaStore::load_from(path.clone());
        assert!(s.favorite_file_names().is_err());
        assert!(s.set_favorite("/b.mp4", true).is_err());
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(b"{\"entries\""), "the original is untouched");
    }

    #[test]
    fn a_missing_sidecar_means_no_favourites() {
        let path = store("missing").path.with_file_name("not-there.json");
        let s = ClipMetaStore::load_from(path);
        assert!(s.favorite_file_names().unwrap().is_empty());
    }

    #[test]
    fn set_favorite_many_stars_all_and_counts_real_changes() {
        let mut s = store("fav");
        let paths = ["/a.mp4".to_string(), "/b.mp4".to_string()];
        assert_eq!(s.set_favorite_many(&paths, true), 2);
        assert!(s.get("/a.mp4").favorite);
        assert!(s.get("/b.mp4").favorite);
        // Re-applying the same value changes nothing.
        assert_eq!(s.set_favorite_many(&paths, true), 0);
        // Unstarring both counts as a change again.
        assert_eq!(s.set_favorite_many(&paths, false), 2);
        assert!(!s.get("/a.mp4").favorite);
        assert!(!s.get("/b.mp4").favorite);
    }

    #[test]
    fn set_favorite_many_with_empty_paths_is_a_noop() {
        let mut s = store("fav-empty");
        assert_eq!(s.set_favorite_many(&[], true), 0);
    }

    #[test]
    fn add_tag_many_appends_the_tag_to_each_clip_once() {
        let mut s = store("tag-add");
        let paths = ["/a.mp4".to_string(), "/b.mp4".to_string()];
        assert_eq!(s.add_tag_many(&paths, "clutch"), 2);
        assert_eq!(s.get("/a.mp4").tags, vec!["clutch"]);
        // Duplicate add changes nothing.
        assert_eq!(s.add_tag_many(&paths, "clutch"), 0);
        assert_eq!(s.get("/b.mp4").tags, vec!["clutch"]);
    }

    #[test]
    fn add_tag_many_cleans_the_tag() {
        let mut s = store("tag-clean");
        let p = ["/a.mp4".to_string()];
        // Trimmed, deduped, length-capped.
        assert_eq!(s.add_tag_many(&p, "  clutch  "), 1);
        assert_eq!(s.get("/a.mp4").tags, vec!["clutch"]);
        // Whitespace-only tags are rejected entirely.
        assert_eq!(s.add_tag_many(&p, "   "), 0);
        assert_eq!(s.get("/a.mp4").tags, vec!["clutch"]);
        // Over-long tags are truncated to MAX_TAG_LEN.
        assert_eq!(s.add_tag_many(&p, &"x".repeat(40)), 1);
        assert_eq!(s.get("/a.mp4").tags, vec!["clutch".to_string(), "x".repeat(24)]);
    }

    #[test]
    fn add_tag_many_stops_at_max_tags() {
        let mut s = store("tag-cap");
        let p = ["/a.mp4".to_string()];
        // Fill a clip to the cap with distinct tags.
        for i in 0..12 {
            assert_eq!(s.add_tag_many(&p, &format!("tag{i}")), 1);
        }
        assert_eq!(s.get("/a.mp4").tags.len(), 12);
        // A 13th distinct tag is silently ignored.
        assert_eq!(s.add_tag_many(&p, "overflow"), 0);
        assert_eq!(s.get("/a.mp4").tags.len(), 12);
    }

    #[test]
    fn remove_tag_many_removes_and_counts_affected_clips() {
        let mut s = store("tag-rm");
        let paths = ["/a.mp4".to_string(), "/b.mp4".to_string()];
        s.add_tag_many(&paths, "clutch");
        s.add_tag_many(&paths, "ace");
        // Removing a tag present on both counts both.
        assert_eq!(s.remove_tag_many(&paths, "clutch"), 2);
        assert_eq!(s.get("/a.mp4").tags, vec!["ace"]);
        assert_eq!(s.get("/b.mp4").tags, vec!["ace"]);
        // Removing a tag nobody has changes nothing.
        assert_eq!(s.remove_tag_many(&paths, "clutch"), 0);
        // A clip that never had the tag is not counted.
        let fresh = ["/c.mp4".to_string()];
        assert_eq!(s.remove_tag_many(&fresh, "ace"), 0);
    }

    #[test]
    fn batch_changes_persist_to_disk() {
        let mut s = store("persist");
        let paths = ["/a.mp4".to_string()];
        s.set_favorite_many(&paths, true);
        s.add_tag_many(&paths, "clutch");
        // The sidecar file was written on each batch call — read it back raw.
        let raw = std::fs::read_to_string(&s.path).unwrap();
        assert!(raw.contains("\"favorite\": true"), "raw: {raw}");
        assert!(raw.contains("clutch"), "raw: {raw}");
    }
}

//! Whole-file writes that cannot leave a half-written file behind.

use std::io::Write;
use std::path::Path;

use parking_lot::Mutex;

/// Replaces `path` with `contents`: writes `<path>.tmp`, flushes it to disk,
/// then renames it over the original. A crash at any point leaves either the
/// old file or the new one. Creates the parent folder if needed.
pub fn write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    // The temp name is fixed, so a crash leaves at most one stray file. Two
    // threads saving at once must therefore take turns.
    static WRITING: Mutex<()> = Mutex::new(());
    let _turn = WRITING.lock();

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let result = write_and_flush(tmp.as_ref(), contents).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_and_flush(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(contents)?;
    // Without this, a power cut can persist the rename but not the data.
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yascreenclipper-atomic-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_and_replaces_without_leaving_a_temp_file() {
        let dir = temp_dir("replace");
        let path = dir.join("nested").join("settings.json");
        write(&path, b"one").unwrap();
        write(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_failed_write_keeps_the_original() {
        let dir = temp_dir("failed");
        let path = dir.join("settings.json");
        write(&path, b"original").unwrap();
        // A folder in the temp file's place makes the write fail.
        std::fs::create_dir(dir.join("settings.json.tmp")).unwrap();
        assert!(write(&path, b"new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::remove_dir_all(&dir).ok();
    }
}

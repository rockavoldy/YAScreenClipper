//! Where log messages go.
//!
//! Debug builds have a console. Release builds don't, so they write to
//! `yascreenclipper.log` next to `settings.json`. At [`LIMIT`] that file becomes
//! `yascreenclipper.old.log`, replacing the previous one, so the two together
//! never take more than twice that.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

const LIMIT: u64 = 1024 * 1024;

/// Starts logging, panics included. `RUST_LOG` overrides what is logged.
///
/// `file` is only created once there is something to write, so a second copy of
/// the app that exits right away doesn't touch the first one's log.
pub fn init(file: PathBuf) {
    let mut builder = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("yascreenclipper=info,warn"),
    );
    if !cfg!(debug_assertions) {
        let file = RotatingFile::new(file, LIMIT);
        builder.target(env_logger::Target::Pipe(Box::new(file)));
    }
    if builder.try_init().is_err() {
        return;
    }

    // Without a console, a panic would otherwise end the app without a trace.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("[yascreenclipper] {info}");
        default_hook(info);
    }));
}

/// The logger writes each message in one piece, so messages are never split
/// between two files.
struct RotatingFile {
    path: PathBuf,
    limit: u64,
    open: Option<File>,
    size: u64,
}

impl RotatingFile {
    fn new(path: PathBuf, limit: u64) -> Self {
        Self {
            path,
            limit,
            open: None,
            size: 0,
        }
    }

    fn file(&mut self) -> io::Result<&mut File> {
        let file = match self.open.take() {
            Some(file) => file,
            None => {
                if let Some(folder) = self.path.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                let file = OpenOptions::new().create(true).append(true).open(&self.path)?;
                self.size = file.metadata()?.len();
                file
            }
        };
        Ok(self.open.insert(file))
    }

    fn rotate(&mut self) {
        self.open = None;
        if std::fs::rename(&self.path, self.path.with_extension("old.log")).is_err() {
            // Something else holds the file. Start over instead, because it must
            // not grow without end.
            let _ = File::create(&self.path);
        }
    }
}

impl Write for RotatingFile {
    fn write(&mut self, message: &[u8]) -> io::Result<usize> {
        self.file()?;
        if self.size > 0 && self.size + message.len() as u64 > self.limit {
            self.rotate();
        }
        self.file()?.write_all(message)?;
        self.size += message.len() as u64;
        Ok(message.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.open.as_mut().map_or(Ok(()), File::flush)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn a_full_log_is_kept_once_and_then_replaced() {
        let dir = std::env::temp_dir().join(format!("yascreenclipper-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // The folder does not exist yet, as on a first launch.
        let path = dir.join("app").join("yascreenclipper.log");
        let old = path.with_file_name("yascreenclipper.old.log");

        let mut log = RotatingFile::new(path.clone(), 10);
        assert!(!path.exists(), "nothing written yet");
        log.write_all(b"one 1\n").unwrap();
        assert_eq!(read(path.clone()), "one 1\n");
        drop(log);

        // The next launch continues the same file, and counts what is in it.
        let mut log = RotatingFile::new(path.clone(), 10);
        log.write_all(b"two 2\n").unwrap();
        assert_eq!((read(path.clone()), read(old.clone())), ("two 2\n".into(), "one 1\n".into()));
        log.write_all(b"a message over the limit\n").unwrap();
        log.write_all(b"three\n").unwrap();
        assert_eq!(read(path), "three\n");
        assert_eq!(read(old), "a message over the limit\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

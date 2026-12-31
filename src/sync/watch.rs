//! OS filesystem watcher for the watch folder.
//!
//! Uses `notify` (FSEvents on macOS, ReadDirectoryChangesW on Windows). Falls
//! back to poll-only when the watcher cannot start.

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct FolderWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    /// Kept alive so the watcher continues delivering events.
    _watcher: Option<RecommendedWatcher>,
}

impl FolderWatcher {
    /// Start watching `root` recursively. Sets `dirty` on any create/modify/remove.
    pub fn start(root: &Path, dirty: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        if !root.is_dir() {
            return Self {
                stop,
                handle: None,
                _watcher: None,
            };
        }

        let (tx, rx) = mpsc::channel();
        let mut watcher = match notify::recommended_watcher(tx) {
            Ok(w) => w,
            Err(err) => {
                crate::logs::append(&format!(
                    "sync: FS watcher unavailable ({err}); using poll only"
                ));
                return Self {
                    stop,
                    handle: None,
                    _watcher: None,
                };
            }
        };
        if let Err(err) = watcher.watch(root, RecursiveMode::Recursive) {
            crate::logs::append(&format!(
                "sync: FS watcher failed to watch {}: {err}; using poll only",
                root.display()
            ));
            return Self {
                stop,
                handle: None,
                _watcher: None,
            };
        }

        let stop_thread = Arc::clone(&stop);
        let dirty_thread = Arc::clone(&dirty);
        // macOS reports real paths, also when `root` goes through a link.
        let watched = if cfg!(windows) { None } else { root.canonicalize().ok() }
            .unwrap_or_else(|| root.to_path_buf());
        let handle = thread::Builder::new()
            .name("fs-watch".into())
            .spawn(move || {
                while !stop_thread.load(Ordering::Acquire) {
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(Ok(event)) => {
                            if event_is_interesting(&event.kind)
                                && !only_ignored_files(&watched, &event.paths)
                            {
                                dirty_thread.store(true, Ordering::Release);
                            }
                        }
                        Ok(Err(_)) => {
                            dirty_thread.store(true, Ordering::Release);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .ok();

        crate::logs::append(&format!("sync: FS watcher active on {}", root.display()));
        Self {
            stop,
            handle,
            _watcher: Some(watcher),
        }
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Unfinished files and OS junk, also inside an ignored folder, are not user
/// changes. A path spelled another way than `root` is judged by its name.
fn only_ignored_files(root: &Path, paths: &[std::path::PathBuf]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|p| {
            p.strip_prefix(root)
                .ok()
                .or(p.file_name().map(Path::new))
                .is_some_and(|rel| rel.iter().any(|n| super::is_ignored(&n.to_string_lossy())))
        })
}

fn event_is_interesting(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn temp_only_events_are_ignored() {
        // Only names inside the watch folder count, not the folder's own path.
        let root = Path::new("/old.tmp/w");
        let only_ignored = |paths: &[&str]| {
            let paths: Vec<_> = paths.iter().map(PathBuf::from).collect();
            only_ignored_files(root, &paths)
        };
        let (tmp, real) = ("/old.tmp/w/docs/.7.bst-tmp", "/old.tmp/w/docs/a.txt");
        assert!(only_ignored(&[tmp]));
        // A rename from temp to target must still wake the engine.
        assert!(!only_ignored(&[tmp, real]));
        assert!(!only_ignored(&[real]));
        assert!(!only_ignored(&["/old.tmp/w"]));
        assert!(!only_ignored(&[]));
        assert!(only_ignored(&["/old.tmp/w/docs/.DS_Store"]));
        assert!(only_ignored(&["/old.tmp/w/.tmp.driveupload/209710"]));
        assert!(only_ignored(&["/elsewhere/.DS_Store"]));
        assert!(!only_ignored(&["/elsewhere/a.txt"]));
    }

    #[test]
    fn only_real_files_wake_the_engine() {
        let root = std::env::temp_dir().join(format!("bst-watch-{}", std::process::id()));
        let drive = root.join(".tmp.driveupload");
        std::fs::create_dir_all(&drive).unwrap();
        let dirty = Arc::new(AtomicBool::new(false));
        let watcher = FolderWatcher::start(&root, Arc::clone(&dirty));
        // Events of the folders made above may still arrive.
        thread::sleep(Duration::from_secs(1));
        dirty.store(false, Ordering::Release);
        for piece in 0..20 {
            std::fs::write(drive.join(piece.to_string()), b"piece").unwrap();
        }
        thread::sleep(Duration::from_secs(1));
        assert!(!dirty.load(Ordering::Acquire), "a piece woke the engine");
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let woke = (0..50).any(|_| {
            thread::sleep(Duration::from_millis(100));
            dirty.load(Ordering::Acquire)
        });
        assert!(woke, "a real file did not wake the engine");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&root);
    }
}

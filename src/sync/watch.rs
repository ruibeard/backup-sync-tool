//! OS filesystem watcher for the watch folder.
//!
//! Uses `notify` (FSEvents on macOS, ReadDirectoryChangesW on Windows). Falls
//! back to poll-only when the watcher cannot start.

use super::engine::Event;
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

/// What the system says about the watch folder.
pub enum Change {
    /// These paths changed. True: a folder there came or moved, so what is in
    /// it is new too.
    Paths(Vec<(PathBuf, bool)>),
    /// Events were lost: look at everything.
    Lost,
}

pub struct FolderWatcher {
    /// Kept alive so the watcher continues delivering events.
    _watcher: RecommendedWatcher,
}

impl FolderWatcher {
    /// Watch `root` recursively. `None`: no events, only the regular walk.
    pub fn start(root: &Path, tx: Sender<Event>) -> Option<Self> {
        // macOS reports real paths, also when `root` goes through a link.
        let watched = if cfg!(windows) { None } else { root.canonicalize().ok() }
            .unwrap_or_else(|| root.to_path_buf());
        let given = root.to_path_buf();
        let report = move |event: notify::Result<notify::Event>| {
            let change = match event {
                Ok(event) if event.need_rescan() => Change::Lost,
                Ok(event) => {
                    if !event_is_interesting(&event.kind) || only_ignored_files(&watched, &event.paths) {
                        return;
                    }
                    let deep = !matches!(event.kind, EventKind::Modify(kind) if !matches!(kind, ModifyKind::Name(_)));
                    let inside = (event.paths.iter())
                        .filter_map(|path| path.strip_prefix(&watched).ok())
                        .filter(|rel| !rel.as_os_str().is_empty())
                        .map(|rel| (given.join(rel), deep))
                        .collect();
                    Change::Paths(inside)
                }
                Err(_) => Change::Lost,
            };
            let _ = tx.send(Event::Disk(change));
        };
        let started = notify::recommended_watcher(report)
            .and_then(|mut watcher| watcher.watch(root, RecursiveMode::Recursive).map(|()| watcher));
        match started {
            Ok(watcher) => {
                crate::logs::append(&format!("sync: FS watcher active on {}", root.display()));
                Some(Self { _watcher: watcher })
            }
            Err(err) => {
                crate::logs::append(&format!(
                    "sync: FS watcher failed on {}: {err}; looking at the whole folder instead",
                    root.display()
                ));
                None
            }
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
    use std::time::Duration;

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
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = FolderWatcher::start(&root, tx);
        // Events of the folders made above may still arrive.
        std::thread::sleep(Duration::from_secs(1));
        rx.try_iter().for_each(drop);
        for piece in 0..20 {
            std::fs::write(drive.join(piece.to_string()), b"piece").unwrap();
        }
        std::thread::sleep(Duration::from_secs(1));
        // Windows also reports the folder itself; that is no file to sync.
        assert!(rx.try_iter().all(|event| match event {
            Event::Disk(Change::Paths(paths)) => paths.iter().all(|(path, _)| *path == drive),
            _ => false,
        }), "a piece woke the engine");
        let file = root.join("a.txt");
        std::fs::write(&file, b"a").unwrap();
        let mut woke = false;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) {
            if let Event::Disk(Change::Paths(paths)) = event {
                woke |= paths.iter().any(|(path, _)| *path == file);
            }
            if woke {
                break;
            }
        }
        assert!(woke, "a real file did not wake the engine");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&root);
    }
}

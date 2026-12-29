//! File status for the Finder icons (macOS).
//!
//! The Finder extension (`src/macos/finder/`) is sandboxed and cannot ask the
//! engine, so the engine writes one small file it can read. The file lists
//! only what is *not* synced; every other file under `root` is, unless it
//! changed after `checked`. That stays true while the app is offline or closed.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Status {
    root: String,
    /// When the last scan of the folder started (UNIX milliseconds).
    checked: u64,
    /// Files that still have to move.
    pending: HashSet<String>,
    /// Files that moved since `checked`, and when.
    done: HashMap<String, u64>,
    /// Files and folders that never sync: ignored or too large.
    skipped: HashSet<String>,
}

#[derive(Default)]
struct Inner {
    status: Status,
    unsaved: bool,
    saved_at: Option<Instant>,
}

pub struct Badges {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl Default for Badges {
    fn default() -> Self {
        Self {
            path: status_path(),
            inner: Mutex::default(),
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Its own folder: the extension may read this folder and nothing else.
fn status_path() -> PathBuf {
    crate::paths::app_support_dir()
        .join("finder")
        .join("status.json")
}

/// No icons: this computer is not paired any more.
pub fn clear() {
    let _ = fs::remove_file(status_path());
}

impl Badges {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Drop the status of another watch folder.
    pub fn clear_unless(&self, root: &str) {
        let known = fs::read_to_string(&self.path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Status>(&raw).ok());
        if known.is_some_and(|status| status.root != root) {
            let _ = fs::remove_file(&self.path);
        }
    }

    /// A new scan has decided every file.
    pub fn planned(
        &self,
        root: String,
        checked: u64,
        pending: HashSet<String>,
        skipped: HashSet<String>,
    ) {
        let mut inner = self.lock();
        inner.status = Status {
            root,
            checked,
            pending,
            done: HashMap::new(),
            skipped,
        };
        inner.unsaved = true;
        inner.saved_at = None;
        drop(inner);
        self.save(true);
    }

    /// One file is now the same on both sides.
    pub fn done(&self, rel: &str) {
        let mut inner = self.lock();
        inner.status.pending.remove(rel);
        inner.status.done.insert(rel.to_string(), now_ms());
        inner.unsaved = true;
    }

    /// Write the status when it changed. Without `now`, a long list is written
    /// less often: 100,000 files every 10 seconds.
    pub fn save(&self, now: bool) {
        if !cfg!(any(test, target_os = "macos")) {
            return;
        }
        let mut inner = self.lock();
        let files = inner.status.pending.len() + inner.status.done.len();
        let wait = Duration::from_millis(files as u64 / 10);
        if !inner.unsaved || (!now && inner.saved_at.is_some_and(|at| at.elapsed() < wait)) {
            return;
        }
        let path = &self.path;
        let tmp = path.with_extension("tmp");
        let saved = serde_json::to_vec(&inner.status)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                fs::create_dir_all(path.parent().unwrap_or(path))
                    .and_then(|()| fs::write(&tmp, raw))
                    .and_then(|()| fs::rename(&tmp, path))
                    .map_err(|e| e.to_string())
            });
        if let Err(err) = saved {
            crate::logs::append(&format!("sync: Finder status not saved: {err}"));
        }
        inner.unsaved = false;
        inner.saved_at = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_file_leaves_the_pending_list() {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<HashSet<_>>();
        let dir = std::env::temp_dir().join(format!("bst-badges-{}", std::process::id()));
        let badges = Badges {
            path: dir.join("status.json"),
            inner: Mutex::default(),
        };
        let read = || serde_json::from_slice::<Status>(&fs::read(&badges.path).unwrap()).unwrap();
        badges.planned("/w".into(), 5, set(&["a.txt", "b/c.txt"]), set(&["tmp"]));
        assert_eq!(read().pending, set(&["a.txt", "b/c.txt"]));

        badges.done("a.txt");
        badges.save(true);
        assert_eq!(read().pending, set(&["b/c.txt"]));
        assert!(read().done["a.txt"] > 5);
        assert_eq!(read().skipped, set(&["tmp"]));

        badges.clear_unless("/w");
        assert!(badges.path.exists());
        badges.clear_unless("/other");
        assert!(!badges.path.exists());
        let _ = fs::remove_dir_all(dir);
    }
}

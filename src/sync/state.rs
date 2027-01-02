//! What this device last synced, per file (JSON under app support).
//!
//! An entry says: at the last sync the bucket held `etag` and the local file
//! had `size` and `mtime_ns`. Comparing both sides with it tells which side
//! changed since. No entry means the device has not seen the file yet.

use super::table::Table;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct SyncState {
    /// The watch folder these entries describe. Empty in older state files.
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub files: Table,
    /// Folders that were on both sides at the last sync.
    #[serde(default)]
    pub folders: BTreeSet<String>,
    /// Changed in the bucket by this device, and not yet told to the server.
    /// Saved, so a restart still tells it. Folders end in "/".
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub untold: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Synced {
    pub etag: String,
    pub size: u64,
    /// Local mtime in nanoseconds (UNIX). 0: only in the bucket, not here.
    pub mtime_ns: u64,
    /// `RemoteFile::sent` of the last site upload this device received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<String>,
}

impl SyncState {
    pub fn load(path: &Path) -> Self {
        let Ok(file) = fs::File::open(path) else {
            return Self::default();
        };
        serde_json::from_reader(BufReader::new(file)).unwrap_or_default()
    }

    /// Load the state for `root`. State from another folder is dropped: its
    /// entries would make files missing here look deleted, and delete them
    /// from the bucket. Without state, files on both sides are compared by hash.
    pub fn load_for(path: &Path, root: &str) -> Self {
        let mut state = Self::load(path);
        if !state.root.is_empty() && state.root != root {
            crate::logs::append(&format!(
                "sync: watch folder changed ({} -> {root}); comparing files by hash",
                state.root
            ));
            state = Self::default();
        }
        state.root = root.to_string();
        state
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("sync state dir: {e}"))?;
        }
        let tmp = path.with_extension("json.tmp");
        let file = fs::File::create(&tmp).map_err(|e| format!("sync state write: {e}"))?;
        let mut file = BufWriter::new(file);
        serde_json::to_writer_pretty(&mut file, self).map_err(|e| e.to_string())?;
        file.flush().map_err(|e| format!("sync state write: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("sync state rename: {e}"))?;
        Ok(())
    }
}

pub fn state_path(device_uuid: &str) -> PathBuf {
    crate::paths::app_support_dir()
        .join("sync")
        .join(format!("{device_uuid}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn save_load_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bst-sync-state-{nanos}"));
        let path = dir.join("state.json");
        let mut state = SyncState::default();
        let synced = Synced {
            etag: "abcd".into(),
            size: 10,
            mtime_ns: 42,
            sent: Some("T1".into()),
        };
        state.files.set_tip("a/b.txt", Some(synced.clone()));
        state.save(&path).unwrap();
        assert_eq!(SyncState::load(&path).files.tip("a/b.txt"), Some(synced));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn state_from_another_folder_is_dropped() {
        let dir = std::env::temp_dir().join(format!("bst-state-root-{}", std::process::id()));
        let path = dir.join("state.json");
        let mut state = SyncState::default();
        state.files.set_tip("a.txt", Some(Synced { etag: "e".into(), size: 1, mtime_ns: 1, sent: None }));
        state.root = "/old".into();
        state.save(&path).unwrap();
        assert_eq!(SyncState::load_for(&path, "/old").files.synced(), 1);
        let other = SyncState::load_for(&path, "/new");
        assert_eq!(other.files.synced(), 0);
        assert_eq!(other.root, "/new");
        let _ = fs::remove_dir_all(dir);
    }
}

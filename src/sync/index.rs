//! What is in the watch folder now, kept up to date from file-system events.
//! A full walk fills it; after that only the paths an event names are read.

use super::{display_rel, is_ignored_path, normalize_rel_path, pool, scan_files, Local, Scan};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub(super) struct Found {
    pub abs: PathBuf,
    pub local: Local,
}

pub(super) type Files = BTreeMap<String, Found>;

#[derive(Default)]
pub(super) struct Index {
    pub files: Files,
    pub folders: BTreeSet<String>,
    /// Folders and names that could not be read, and why.
    pub unreadable: BTreeMap<String, String>,
    /// Something changed while it was read: walk again soon.
    pub unsure: bool,
}

/// Readers that ask Windows for size and time at once.
const STAT_WORKERS: usize = 8;

impl Index {
    pub fn read(root: &Path) -> Result<Self, String> {
        Self::from_scan(scan_files(root)?)
    }

    fn from_scan(scan: Scan) -> Result<Self, String> {
        let found: Vec<(String, PathBuf)> = scan.files.into_iter().collect();
        let stats = pool::parallel_map(&found, STAT_WORKERS, |(_, abs)| Local::read(abs));
        let mut index = Self {
            folders: scan.folders,
            unreadable: scan.unreadable,
            unsure: scan.vanished,
            ..Self::default()
        };
        for ((rel, abs), local) in found.into_iter().zip(stats) {
            match local {
                Ok(local) => {
                    index.files.insert(rel, Found { abs, local });
                }
                // Gone or locked since the walk saw it. Not the same as deleted.
                Err(reason) => {
                    index.unsure = true;
                    index.unreadable.insert(rel, if abs.exists() { reason } else { String::new() });
                }
            }
        }
        Ok(index)
    }

    /// Read one path again. Returns the paths that differ from before.
    /// `deep`: the folder came or moved, so everything in it is read too.
    pub fn refresh(&mut self, root: &Path, abs: &Path, deep: bool) -> Vec<String> {
        let Ok(rel) = abs.strip_prefix(root).map_err(|_| ()).and_then(|p| normalize_rel_path(p).map_err(|_| ()))
        else {
            self.unsure = true;
            return Vec::new();
        };
        if is_ignored_path(&rel) {
            return Vec::new();
        }
        match std::fs::symlink_metadata(abs) {
            Ok(meta) if meta.is_file() => {
                let mut changed = self.forget_folder(&rel);
                self.add_parents(&rel, &mut changed);
                match Local::read(abs) {
                    Ok(local) => {
                        if self.files.get(&rel).map(|f| f.local) != Some(local) {
                            changed.push(rel.clone());
                        }
                        self.files.insert(rel, Found { abs: abs.to_path_buf(), local });
                    }
                    Err(_) => self.unsure = true,
                }
                changed
            }
            Ok(meta) if meta.is_dir() => {
                let known = self.folders.contains(&rel);
                if known && !deep {
                    return Vec::new();
                }
                self.refresh_folder(root, abs, &rel)
            }
            // Links and devices never sync.
            Ok(_) => self.forget(&rel),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => self.forget(&rel),
            Err(_) => {
                self.unsure = true;
                Vec::new()
            }
        }
    }

    fn refresh_folder(&mut self, root: &Path, abs: &Path, rel: &str) -> Vec<String> {
        let inside = match scan_files(abs).and_then(Self::from_scan) {
            Ok(inside) if !inside.unsure && inside.unreadable.is_empty() => inside,
            _ => {
                self.unsure = true;
                return Vec::new();
            }
        };
        debug_assert_eq!(display_rel(root, abs), rel);
        let mut changed = Vec::new();
        self.add_parents(rel, &mut changed);
        let old_files: Vec<String> = inside_of(&self.files, rel).cloned().collect();
        let old_folders: Vec<String> = self.folders_in(rel);
        let files: Files = (inside.files.into_iter()).map(|(name, f)| (format!("{rel}/{name}"), f)).collect();
        let mut folders: BTreeSet<String> =
            inside.folders.into_iter().map(|name| format!("{rel}/{name}")).collect();
        folders.insert(rel.to_string());
        for old in old_files {
            if !files.contains_key(&old) {
                self.files.remove(&old);
                changed.push(old);
            }
        }
        for old in old_folders {
            if !folders.contains(&old) {
                self.folders.remove(&old);
                changed.push(old);
            }
        }
        for folder in folders {
            if self.folders.insert(folder.clone()) {
                changed.push(folder);
            }
        }
        for (name, found) in files {
            if self.files.get(&name).map(|f| f.local) != Some(found.local) {
                changed.push(name.clone());
            }
            self.files.insert(name, found);
        }
        changed
    }

    fn add_parents(&mut self, rel: &str, changed: &mut Vec<String>) {
        for (i, _) in rel.match_indices('/') {
            if self.folders.insert(rel[..i].to_string()) {
                changed.push(rel[..i].to_string());
            }
        }
    }

    fn folders_in(&self, rel: &str) -> Vec<String> {
        let prefix = format!("{rel}/");
        (self.folders.range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded)))
            .take_while(|f| f.starts_with(&prefix))
            .cloned()
            .collect()
    }

    fn forget_folder(&mut self, rel: &str) -> Vec<String> {
        if self.folders.contains(rel) { self.forget(rel) } else { Vec::new() }
    }

    /// The path is gone, with everything that was in it.
    pub fn forget(&mut self, rel: &str) -> Vec<String> {
        let mut gone: Vec<String> = inside_of(&self.files, rel).cloned().collect();
        gone.extend(self.files.contains_key(rel).then(|| rel.to_string()));
        for file in &gone {
            self.files.remove(file);
        }
        let mut folders = self.folders_in(rel);
        folders.extend(self.folders.contains(rel).then(|| rel.to_string()));
        for folder in &folders {
            self.folders.remove(folder);
        }
        gone.extend(folders);
        gone
    }
}

fn inside_of<'a>(files: &'a Files, rel: &str) -> impl Iterator<Item = &'a String> {
    let prefix = format!("{rel}/");
    (files.range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded)))
        .map(|(name, _)| name)
        .take_while(move |name| name.starts_with(&prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// After every change the index equals a fresh walk.
    #[test]
    fn events_keep_the_index_equal_to_the_disk() {
        let root = std::env::temp_dir().join(format!("bst-index-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/1.txt"), b"1").unwrap();
        fs::write(root.join("a b.txt"), b"sorts between a and a/").unwrap();
        let mut index = Index::read(&root).unwrap();
        let mut check = |what: &str, paths: &[&str], deep: bool, changes: usize| {
            let changed: Vec<String> =
                paths.iter().flat_map(|p| index.refresh(&root, &root.join(p), deep)).collect();
            assert_eq!(changed.len(), changes, "{what}: {changed:?}");
            let fresh = Index::read(&root).unwrap();
            let facts = |i: &Index| -> Vec<(String, Local)> {
                i.files.iter().map(|(n, f)| (n.clone(), f.local)).collect()
            };
            assert_eq!(facts(&index), facts(&fresh), "{what}");
            assert_eq!(index.folders, fresh.folders, "{what}");
            assert!(!index.unsure);
        };
        check("nothing", &["a", "a/b/1.txt", "a b.txt"], true, 0);
        fs::write(root.join("a/b/1.txt"), b"longer").unwrap();
        check("edit", &["a/b/1.txt"], false, 1);
        fs::create_dir_all(root.join("new/deep")).unwrap();
        fs::write(root.join("new/deep/2.txt"), b"2").unwrap();
        check("file in a new folder", &["new/deep/2.txt"], false, 3);
        fs::rename(root.join("a"), root.join("z")).unwrap();
        check("folder renamed", &["a", "z"], true, 6);
        fs::write(root.join("z/x.tmp"), b"ignored").unwrap();
        check("unfinished file", &["z/x.tmp"], false, 0);
        fs::remove_dir_all(root.join("z/b")).unwrap();
        fs::write(root.join("z/b"), b"now a file").unwrap();
        check("folder became a file", &["z/b"], false, 3);
        fs::remove_dir_all(root.join("new")).unwrap();
        check("folder deleted", &["new"], false, 3);
        let _ = fs::remove_dir_all(&root);
    }
}

//! What is in the watch folder now, kept up to date from file-system events.
//! A full walk fills it; after that only the paths an event names are read.
//! The files themselves are in the `Table`.

use super::table::Table;
use super::{display_rel, is_ignored, is_ignored_path, normalize_rel_path, pool, Local};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Index {
    pub folders: BTreeSet<String>,
    /// Folders and names that could not be read, and why. The reason is empty
    /// for what was deleted during the walk.
    pub unreadable: BTreeMap<String, String>,
    /// Something changed while it was read: walk again soon.
    pub unsure: bool,
}

/// Readers that ask Windows for size and time at once.
const STAT_WORKERS: usize = 8;

impl Index {
    /// Walk the watch folder. Only the root must be readable: one bad
    /// subfolder is reported, and the rest still syncs.
    pub fn read(root: &Path, table: &mut Table) -> Result<Self, String> {
        let mut index = Self::default();
        let mut seen = HashSet::new();
        index.walk(root, root, &mut |folder, files| {
            table.set_folder(&folder, files);
            seen.insert(folder);
        })?;
        for folder in table.folders_here("") {
            if !seen.contains(&folder) {
                table.set_folder(&folder, Vec::new());
            }
        }
        Ok(index)
    }

    /// Read `start` and everything in it, one folder at a time.
    fn walk(
        &mut self,
        root: &Path,
        start: &Path,
        found: &mut dyn FnMut(String, Vec<(String, Local)>),
    ) -> Result<(), String> {
        let mut stack = vec![start.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let rel = display_rel(root, &dir);
            match self.read_dir(root, &dir, &mut stack) {
                Ok(files) => found(rel, files),
                Err(err) if dir == start => return Err(format!("read_dir {}: {err}", dir.display())),
                Err(err) => {
                    let gone = is_gone(&dir);
                    self.unsure |= gone;
                    self.folders.remove(&rel);
                    self.unreadable.insert(rel, if gone { String::new() } else { err.to_string() });
                }
            }
        }
        Ok(())
    }

    /// The files in one folder. Its folders go on the stack.
    fn read_dir(&mut self, root: &Path, dir: &Path, stack: &mut Vec<PathBuf>) -> std::io::Result<Vec<(String, Local)>> {
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if is_ignored(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let kind = entry.file_type()?;
            // Links and devices never sync.
            if !kind.is_dir() && !kind.is_file() {
                continue;
            }
            let path = entry.path();
            match normalize_rel_path(path.strip_prefix(root).unwrap_or(&path)) {
                Ok(rel) if kind.is_dir() => folders.push((rel, path)),
                Ok(rel) => files.push((rel, path)),
                Err(reason) => {
                    self.unreadable.insert(display_rel(root, &path), reason);
                }
            }
        }
        for (rel, path) in folders {
            self.folders.insert(rel);
            stack.push(path);
        }
        let stats = pool::parallel_map(&files, STAT_WORKERS, |(_, path)| Local::read(path));
        let mut read = Vec::with_capacity(files.len());
        for ((rel, path), local) in files.into_iter().zip(stats) {
            match local {
                Ok(local) => read.push((rel.rsplit('/').next().unwrap_or(&rel).to_string(), local)),
                // Gone or locked since the walk saw it. Not the same as deleted.
                Err(reason) => {
                    self.unsure = true;
                    self.unreadable.insert(rel, if path.exists() { reason } else { String::new() });
                }
            }
        }
        Ok(read)
    }

    /// Read one path again. Returns the paths that differ from before.
    /// `deep`: the folder came or moved, so everything in it is read too.
    pub fn refresh(&mut self, table: &mut Table, root: &Path, abs: &Path, deep: bool) -> Vec<String> {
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
                let mut changed = if self.folders.contains(&rel) { self.forget(table, &rel) } else { Vec::new() };
                self.add_parents(&rel, &mut changed);
                match Local::read(abs) {
                    Ok(local) => changed.extend(table.set_here(&rel, Some(local)).then_some(rel)),
                    Err(_) => self.unsure = true,
                }
                changed
            }
            Ok(meta) if meta.is_dir() => {
                let known = self.folders.contains(&rel);
                if known && !deep {
                    return Vec::new();
                }
                self.refresh_folder(table, root, abs, &rel)
            }
            Ok(_) => self.forget(table, &rel),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => self.forget(table, &rel),
            Err(_) => {
                self.unsure = true;
                Vec::new()
            }
        }
    }

    fn refresh_folder(&mut self, table: &mut Table, root: &Path, abs: &Path, rel: &str) -> Vec<String> {
        let mut inside = Self::default();
        let mut read = BTreeMap::new();
        let walked = inside.walk(root, abs, &mut |folder, files| {
            read.insert(folder, files);
        });
        if walked.is_err() || inside.unsure || !inside.unreadable.is_empty() {
            self.unsure = true;
            return Vec::new();
        }
        let mut changed = Vec::new();
        self.add_parents(rel, &mut changed);
        // A file with this name made place for the folder.
        changed.extend(table.set_here(rel, None).then(|| rel.to_string()));
        for folder in table.folders_here(rel) {
            read.entry(folder).or_default();
        }
        for (folder, files) in read {
            changed.extend(table.set_folder(&folder, files));
        }
        inside.folders.insert(rel.to_string());
        for old in self.folders_in(rel) {
            if !inside.folders.contains(&old) {
                self.folders.remove(&old);
                changed.push(old);
            }
        }
        for folder in inside.folders {
            if self.folders.insert(folder.clone()) {
                changed.push(folder);
            }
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

    /// The path is gone, with everything that was in it.
    pub fn forget(&mut self, table: &mut Table, rel: &str) -> Vec<String> {
        let mut gone: Vec<String> = table.set_here(rel, None).then(|| rel.to_string()).into_iter().collect();
        for folder in table.folders_here(rel) {
            gone.extend(table.set_folder(&folder, Vec::new()));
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

fn is_gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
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
        let mut table = Table::default();
        let mut index = Index::read(&root, &mut table).unwrap();
        let mut check = |what: &str, paths: &[&str], deep: bool, changes: usize| {
            let changed: Vec<String> =
                paths.iter().flat_map(|p| index.refresh(&mut table, &root, &root.join(p), deep)).collect();
            assert_eq!(changed.len(), changes, "{what}: {changed:?}");
            let mut walked = Table::default();
            let fresh = Index::read(&root, &mut walked).unwrap();
            let facts = |table: &Table| -> Vec<(String, Option<Local>)> {
                table.unsettled(false).into_iter().map(|n| (n.clone(), table.here(&n))).collect()
            };
            assert_eq!(facts(&table), facts(&walked), "{what}");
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

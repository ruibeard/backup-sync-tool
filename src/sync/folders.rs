//! Folders sync like files. In the bucket a folder exists when a file is under
//! it, or when it has an entry of its own: an empty object named `folder/`.
//! Only folders without files need one.

use super::client::RemoteFile;
use super::index::Files;
use super::state::SyncState;
use super::{lock, safe_join, under, Ctx, Plan};
use crate::logs;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// Folder work for one round, each list sorted (a parent before its children).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct FolderPlan {
    /// Made on another device: make it here.
    pub make_local: Vec<String>,
    /// Gone on another device: remove it here once it is empty.
    pub remove_local: Vec<String>,
    /// Empty here and new to the bucket: give it an entry.
    pub add_entry: Vec<String>,
    /// Gone here: remove its entry.
    pub drop_entry: Vec<String>,
    /// On both sides now.
    pub both: BTreeSet<String>,
}

/// Every folder above `rel`: "a/b/c.txt" -> "a", "a/b".
fn parents(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/').map(move |(i, _)| &rel[..i])
}

fn above<'a>(files: impl Iterator<Item = &'a String>) -> HashSet<&'a str> {
    files.flat_map(|rel| parents(rel)).collect()
}

/// True when a folder came or went in the bucket since the last sync.
pub(super) fn folders_differ(
    state: &SyncState,
    entries: &BTreeSet<String>,
    remote: &HashMap<String, RemoteFile>,
    unreadable: &BTreeMap<String, String>,
    stuck: &HashSet<String>,
) -> bool {
    let holds_more = above(remote.keys().chain(entries));
    entries.iter().any(|f| !state.folders.contains(f) && !under(f, unreadable))
        || state.folders.iter().any(|f| {
            !entries.contains(f)
                && !holds_more.contains(f.as_str())
                && !under(f, unreadable)
                && !stuck.contains(f)
        })
}

/// Compare the folders on both sides with the last sync. `plan` is the file
/// work of the same plan: a folder it empties here stays, as an empty one.
#[allow(clippy::too_many_arguments)]
pub(super) fn plan_folders(
    state: &SyncState,
    local: &BTreeSet<String>,
    entries: &BTreeSet<String>,
    files: &Files,
    remote: &HashMap<String, RemoteFile>,
    plan: &Plan,
    unreadable: &BTreeMap<String, String>,
    busy: &HashSet<String>,
) -> FolderPlan {
    let leaves_bucket: HashSet<&String> = (plan.remote_deletes.iter())
        .chain(plan.remote_moves.iter().filter_map(|m| m.from.as_ref()))
        // Being deleted or renamed right now.
        .chain(busy.iter().filter(|rel| !files.contains_key(*rel)))
        .collect();
    let leaves_here: HashSet<&String> = (plan.local_deletes.iter())
        .chain(plan.local_moves.iter().filter(|m| m.rename).map(|m| &m.from))
        .collect();
    let deleted_here = |rel: &String| state.folders.contains(rel) && !local.contains(rel);
    let in_bucket = above(remote.keys().chain(entries));
    let stays_in_bucket = above(
        (remote.keys().filter(|rel| !leaves_bucket.contains(rel)))
            .chain(entries.iter().filter(|rel| !deleted_here(rel))),
    );
    let stays_here = above(files.keys().filter(|rel| !leaves_here.contains(rel)));
    let emptied_here = above(leaves_here.iter().copied());
    // As for files: an empty listing after a real sync deletes nothing here.
    let keep_local = remote.is_empty() && entries.is_empty();

    let mut out = FolderPlan::default();
    for folder in (local.iter().chain(entries).chain(&state.folders)).collect::<BTreeSet<_>>() {
        let name = folder.as_str();
        let known = state.folders.contains(folder);
        let entry = entries.contains(folder);
        if under(name, unreadable) || busy.contains(&format!("{name}/")) {
            if known {
                out.both.insert(folder.clone());
            }
            continue;
        }
        if !local.contains(folder) {
            if known {
                // Deleted here. Files still to come down make it again.
                if entry {
                    out.drop_entry.push(folder.clone());
                }
            } else if entry {
                out.make_local.push(folder.clone());
                out.both.insert(folder.clone());
            }
            continue;
        }
        if entry || stays_in_bucket.contains(name) {
            out.both.insert(folder.clone());
        } else if stays_here.contains(name) {
            // Its files still have to go up: not on both sides yet. Called
            // known now, it would look deleted elsewhere if they go first.
        } else if (known || emptied_here.contains(name)) && !in_bucket.contains(name) && !keep_local {
            out.remove_local.push(folder.clone());
        } else {
            out.add_entry.push(folder.clone());
            out.both.insert(folder.clone());
        }
    }
    out
}

/// Remove folders that went elsewhere. One that still holds something this app
/// never syncs stays, and counts as synced. Returns the removed ones.
pub(super) fn remove_folders(ctx: &Ctx, plan: &mut FolderPlan) -> Vec<String> {
    let mut stuck = HashSet::new();
    let mut removed = Vec::new();
    // Deepest first, so a parent is empty when its turn comes.
    for rel in plan.remove_local.drain(..).rev() {
        let Ok(dir) = safe_join(&ctx.root, &rel) else { continue };
        if remove_folder_if_empty(&dir) {
            removed.push(rel);
        } else if fs::symlink_metadata(&dir).is_ok() {
            stuck.insert(rel.clone());
            plan.both.insert(rel);
        }
    }
    *lock(&ctx.stuck_folders) = stuck;
    if !removed.is_empty() {
        logs::append(&format!("sync: removed {} folder(s) here", removed.len()));
    }
    removed
}

/// Make folders that came elsewhere. Returns the ones that are here now.
pub(super) fn make_folders(ctx: &Ctx, plan: &mut FolderPlan) -> Vec<String> {
    let mut made = Vec::new();
    for rel in plan.make_local.drain(..) {
        match safe_join(&ctx.root, &rel).map(fs::create_dir_all) {
            Ok(Ok(())) => made.push(rel),
            failed => {
                logs::append(&format!("sync: make folder {rel} failed: {failed:?}"));
                plan.both.remove(&rel);
            }
        }
    }
    if !made.is_empty() {
        logs::append(&format!("sync: made {} folder(s) here", made.len()));
    }
    made
}

/// Files the system puts in a folder by itself. They don't keep it alive.
const FOLDER_JUNK: &[&str] = &[".DS_Store", ".localized", "Icon\r", "Thumbs.db", "desktop.ini"];

/// Remove the folders that held `gone` (files another device deleted or moved
/// away) and have nothing left in them, deepest first. Never the watch folder.
pub(super) fn remove_emptied_folders(root: &Path, gone: &[String]) {
    let mut folders: Vec<&str> = gone
        .iter()
        .flat_map(|rel| parents(rel))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    folders.sort_by_key(|rel| std::cmp::Reverse(rel.matches('/').count()));
    let mut removed = 0u64;
    for rel in folders {
        let Ok(dir) = safe_join(root, rel) else { continue };
        if dir != root && remove_folder_if_empty(&dir) {
            removed += 1;
        }
    }
    if removed > 0 {
        logs::append(&format!("sync: removed {removed} emptied folder(s)"));
    }
}

fn remove_folder_if_empty(dir: &Path) -> bool {
    // A link to a folder elsewhere is not ours to remove.
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir).and_then(|all| all.collect::<Result<Vec<_>, _>>()) else {
        return false;
    };
    let junk = |entry: &fs::DirEntry| {
        let name = entry.file_name();
        entry.file_type().is_ok_and(|ft| ft.is_file())
            && FOLDER_JUNK.iter().any(|n| name.to_string_lossy().eq_ignore_ascii_case(n))
    };
    if !entries.iter().all(junk) {
        return false;
    }
    for entry in &entries {
        let _ = fs::remove_file(entry.path());
    }
    // Fails, and keeps the folder, when a file arrived in the meantime.
    fs::remove_dir(dir).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// Plan with files only in the bucket (`remote`) and here (`files`).
    fn plan(known: &[&str], local: &[&str], entries: &[&str], files: &[&str], remote: &[&str], work: &Plan) -> FolderPlan {
        let state = SyncState { folders: set(known), ..SyncState::default() };
        let local_file = super::super::Local { size: 1, mtime_ns: 1 };
        let found = super::super::index::Found { abs: std::path::PathBuf::new(), local: local_file };
        let files = files.iter().map(|f| (f.to_string(), found.clone())).collect();
        let remote = remote
            .iter()
            .map(|f| {
                let file = RemoteFile {
                    path: f.to_string(),
                    size: 1,
                    etag: "e".into(),
                    modified: String::new(),
                    sent: None,
                };
                (f.to_string(), file)
            })
            .collect();
        plan_folders(&state, &set(local), &set(entries), &files, &remote, work, &BTreeMap::new(), &HashSet::new())
    }

    #[test]
    fn empty_folders_follow_both_ways() {
        let none = Plan::default();
        // `x.txt` keeps the listing from looking wiped.
        let run = |known: &[&str], local: &[&str], entries: &[&str]| {
            plan(known, local, entries, &["x.txt"], &["x.txt"], &none)
        };
        assert_eq!(run(&[], &["new"], &[]).add_entry, ["new"]);
        assert_eq!(run(&[], &[], &["new"]).make_local, ["new"]);
        assert_eq!(run(&["old"], &["old"], &[]).remove_local, ["old"]);
        assert_eq!(run(&["old"], &[], &["old"]).drop_entry, ["old"]);
        let same = run(&["a"], &["a"], &["a"]);
        assert_eq!(same, FolderPlan { both: set(&["a"]), ..FolderPlan::default() });
        // Gone on both sides: forgotten.
        assert_eq!(run(&["a"], &[], &[]), FolderPlan::default());
    }

    #[test]
    fn a_folder_emptied_here_stays_and_one_emptied_elsewhere_goes() {
        let deleted_here = Plan { remote_deletes: vec!["d/a.txt".into()], ..Plan::default() };
        let p = plan(&["d"], &["d"], &[], &["x.txt"], &["x.txt", "d/a.txt"], &deleted_here);
        assert_eq!((p.add_entry, p.remove_local), (vec!["d".to_string()], vec![]));
        let deleted_there = Plan { local_deletes: vec!["d/a.txt".into()], ..Plan::default() };
        for known in [&["d"][..], &[]] {
            let p = plan(known, &["d"], &[], &["x.txt", "d/a.txt"], &["x.txt"], &deleted_there);
            assert_eq!((p.add_entry, p.remove_local), (vec![], vec!["d".to_string()]));
        }
    }

    #[test]
    fn a_folder_whose_files_never_went_up_is_new() {
        let none = Plan::default();
        let p = plan(&[], &["d"], &[], &["x.txt", "d/a.txt"], &["x.txt"], &none);
        assert_eq!(p, FolderPlan::default());
        // The file is deleted before its upload: the folder is still new.
        let p = plan(&[], &["d"], &[], &["x.txt"], &["x.txt"], &none);
        assert_eq!((p.add_entry, p.remove_local), (vec!["d".to_string()], vec![]));
    }

    #[test]
    fn a_parent_of_empty_folders_counts() {
        let none = Plan::default();
        // The bucket knows only the child.
        let p = plan(&["a", "a/b"], &["a", "a/b"], &["a/b"], &["x.txt"], &["x.txt"], &none);
        assert_eq!(p, FolderPlan { both: set(&["a", "a/b"]), ..FolderPlan::default() });
        // The child was deleted here: the parent stays, as an empty folder.
        let p = plan(&["a", "a/b"], &["a"], &["a/b"], &["x.txt"], &["x.txt"], &none);
        assert_eq!((p.add_entry, p.drop_entry), (vec!["a".to_string()], vec!["a/b".to_string()]));
        // Both were deleted on another device.
        let p = plan(&["a", "a/b"], &["a", "a/b"], &[], &["x.txt"], &["x.txt"], &none);
        assert_eq!(p.remove_local, ["a", "a/b"]);
    }

    #[test]
    fn a_wiped_listing_removes_no_folder() {
        let p = plan(&["d"], &["d"], &[], &[], &[], &Plan::default());
        assert!(p.remove_local.is_empty());
        assert_eq!(p.add_entry, ["d"]);
    }

    #[test]
    fn emptied_folders_go_and_used_ones_stay() {
        let root = std::env::temp_dir().join(format!("bst-emptied-{}", std::process::id()));
        for dir in ["gone/deep/er", "kept/gone", "ignored", "untouched"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("gone/.DS_Store"), b"x").unwrap();
        fs::write(root.join("gone/deep/Thumbs.db"), b"x").unwrap();
        fs::write(root.join("kept/mine.txt"), b"x").unwrap();
        fs::write(root.join("ignored/film.mp4.part"), b"x").unwrap();
        let gone = ["gone/deep/er/a.txt", "gone/b.txt", "kept/gone/c.txt", "ignored/d.txt", "top.txt"];
        remove_emptied_folders(&root, &gone.map(String::from));
        assert!(!root.join("gone").exists());
        assert!(!root.join("kept/gone").exists() && root.join("kept/mine.txt").exists());
        assert!(root.join("ignored/film.mp4.part").exists());
        assert!(root.join("untouched").exists());
        remove_emptied_folders(&root, &["a.txt".into()]);
        assert!(root.exists());
        let _ = fs::remove_dir_all(root);
    }
}

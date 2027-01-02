//! What is known of each file: what this device last synced (`tip`), what the
//! bucket holds (`cloud`) and what is in the watch folder (`here`).
//!
//! Nearly always all three say the same, so one small record holds them. Only
//! a file that still has to move takes more. Names are kept per folder.

use super::client::RemoteFile;
use super::state::Synced;
use super::Local;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::ops::Bound;

#[derive(Debug, Default)]
pub struct Table {
    /// The watch folder itself is "".
    folders: BTreeMap<Box<str>, Folder>,
}

#[derive(Debug, Default)]
struct Folder {
    /// Sorted by name.
    rows: Vec<Row>,
    /// All names after each other: thousands of small texts take much more.
    names: String,
    /// Bytes in `names` of files that are gone.
    unused: usize,
}

#[derive(Debug)]
struct Row {
    at: u32,
    len: u32,
    known: Known,
}

impl Folder {
    fn name(&self, row: &Row) -> &str {
        &self.names[row.at as usize..][..row.len as usize]
    }

    fn find(&self, name: &str) -> Result<usize, usize> {
        self.rows.binary_search_by(|row| self.name(row).cmp(name))
    }

    fn insert(&mut self, i: usize, name: &str, known: Known) {
        // Doubling would leave half of a big folder unused.
        if self.rows.len() == self.rows.capacity() {
            self.rows.reserve_exact(self.rows.len() / 16 + 4);
        }
        if self.names.capacity() - self.names.len() < name.len() {
            self.names.reserve_exact(self.names.len() / 16 + name.len());
        }
        let row = Row { at: self.names.len() as u32, len: name.len() as u32, known };
        self.names.push_str(name);
        self.rows.insert(i, row);
    }

    fn remove(&mut self, i: usize) {
        self.unused += self.rows.remove(i).len as usize;
        if self.unused > self.names.len() / 4 {
            self.tidy();
        }
    }

    /// Keep only the names in use, and no spare room.
    fn tidy(&mut self) {
        let mut names = String::with_capacity(self.rows.iter().map(|row| row.len as usize).sum());
        for row in &mut self.rows {
            let at = names.len() as u32;
            names.push_str(&self.names[row.at as usize..][..row.len as usize]);
            row.at = at;
        }
        (self.names, self.unused) = (names, 0);
        self.rows.shrink_to_fit();
    }
}

#[derive(Debug)]
enum Known {
    /// Synced as this; `cloud` and `here` tell which sides have it now.
    Same { md5: [u8; 16], size: u64, mtime_ns: u64, cloud: bool, here: bool },
    Mixed(Box<Entry>),
}

#[derive(Debug, Default)]
pub struct Entry {
    pub tip: Option<Synced>,
    pub cloud: Option<RemoteFile>,
    pub(super) here: Option<Local>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Cloud,
    Here,
}

impl Known {
    /// `None`: nothing is known.
    fn pack(entry: Entry) -> Option<Self> {
        let Entry { tip, cloud, here } = &entry;
        if let Some(tip) = tip {
            let md5 = md5_bytes(&tip.etag).filter(|_| {
                tip.sent.is_none()
                    && cloud.as_ref().is_none_or(|c| c.etag == tip.etag && c.size == tip.size && c.sent.is_none())
                    && here.is_none_or(|h| (h.size, h.mtime_ns) == (tip.size, tip.mtime_ns))
            });
            if let Some(md5) = md5 {
                let (cloud, here) = (cloud.is_some(), here.is_some());
                return Some(Known::Same { md5, size: tip.size, mtime_ns: tip.mtime_ns, cloud, here });
            }
        } else if cloud.is_none() && here.is_none() {
            return None;
        }
        Some(Known::Mixed(Box::new(entry)))
    }

    fn tip(&self) -> Option<Synced> {
        match self {
            Known::Same { md5, size, mtime_ns, .. } => {
                Some(Synced { etag: hex::encode(md5), size: *size, mtime_ns: *mtime_ns, sent: None })
            }
            Known::Mixed(entry) => entry.tip.clone(),
        }
    }

    /// When the object came is not kept once it is synced.
    fn cloud(&self, path: &str) -> Option<RemoteFile> {
        match self {
            Known::Same { md5, size, cloud, .. } => cloud.then(|| RemoteFile {
                path: path.to_string(),
                size: *size,
                etag: hex::encode(md5),
                modified: String::new(),
                sent: None,
            }),
            Known::Mixed(entry) => entry.cloud.clone(),
        }
    }

    fn here(&self) -> Option<Local> {
        match self {
            Known::Same { size, mtime_ns, here, .. } => here.then_some(Local { size: *size, mtime_ns: *mtime_ns }),
            Known::Mixed(entry) => entry.here,
        }
    }

    fn has(&self, side: Side) -> bool {
        match (self, side) {
            (Known::Same { cloud, .. }, Side::Cloud) => *cloud,
            (Known::Same { here, .. }, Side::Here) => *here,
            (Known::Mixed(entry), Side::Cloud) => entry.cloud.is_some(),
            (Known::Mixed(entry), Side::Here) => entry.here.is_some(),
        }
    }

    /// Size and mtime of the last sync.
    fn synced(&self) -> Option<(u64, u64)> {
        match self {
            Known::Same { size, mtime_ns, .. } => Some((*size, *mtime_ns)),
            Known::Mixed(entry) => entry.tip.as_ref().map(|tip| (tip.size, tip.mtime_ns)),
        }
    }
}

/// Only lowercase hex, so the text comes back exactly as it was.
fn md5_bytes(etag: &str) -> Option<[u8; 16]> {
    let mut md5 = [0; 16];
    let exact = !etag.bytes().any(|b| b.is_ascii_uppercase()) && hex::decode_to_slice(etag, &mut md5).is_ok();
    exact.then_some(md5)
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_string() } else { format!("{folder}/{name}") }
}

impl Table {
    fn known(&self, path: &str) -> Option<&Known> {
        let (folder, name) = split(path);
        let folder = self.folders.get(folder)?;
        folder.find(name).ok().map(|i| &folder.rows[i].known)
    }

    /// Folder, name, and what is known.
    fn rows(&self) -> impl Iterator<Item = (&str, &str, &Known)> {
        (self.folders.iter())
            .flat_map(|(path, folder)| folder.rows.iter().map(move |row| (&**path, folder.name(row), &row.known)))
    }

    pub fn get(&self, path: &str) -> Entry {
        self.known(path).map_or_else(Entry::default, |known| Entry {
            tip: known.tip(),
            cloud: known.cloud(path),
            here: known.here(),
        })
    }

    pub fn tip(&self, path: &str) -> Option<Synced> {
        self.known(path)?.tip()
    }

    pub fn cloud(&self, path: &str) -> Option<RemoteFile> {
        self.known(path)?.cloud(path)
    }

    pub(super) fn here(&self, path: &str) -> Option<Local> {
        self.known(path)?.here()
    }

    fn update(&mut self, path: &str, change: impl FnOnce(&mut Entry)) {
        let (folder, name) = split(path);
        let mut entry = self.get(path);
        change(&mut entry);
        let known = Known::pack(entry);
        if known.is_some() && !self.folders.contains_key(folder) {
            self.folders.insert(folder.into(), Folder::default());
        }
        let Some(rows) = self.folders.get_mut(folder) else { return };
        match (rows.find(name), known) {
            (Ok(i), Some(known)) => rows.rows[i].known = known,
            (Ok(i), None) => rows.remove(i),
            (Err(i), Some(known)) => rows.insert(i, name, known),
            (Err(_), None) => {}
        }
        if rows.rows.is_empty() {
            self.folders.remove(folder);
        }
    }

    pub fn set_tip(&mut self, path: &str, tip: Option<Synced>) {
        self.update(path, |entry| entry.tip = tip);
    }

    pub fn set_cloud(&mut self, path: &str, file: Option<RemoteFile>) {
        self.update(path, |entry| entry.cloud = file);
    }

    /// True when that is new.
    pub(super) fn set_here(&mut self, path: &str, local: Option<Local>) -> bool {
        let new = self.here(path) != local;
        if new {
            self.update(path, |entry| entry.here = local);
        }
        new
    }

    /// The bucket holds these files and no others.
    pub fn set_clouds(&mut self, mut files: Vec<RemoteFile>) {
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let listed = |path: &str| files.binary_search_by(|f| (*f.path).cmp(path)).is_ok();
        let gone: Vec<String> = (self.rows())
            .filter(|(_, _, known)| known.has(Side::Cloud))
            .map(|(folder, name, _)| join(folder, name))
            .filter(|path| !listed(path))
            .collect();
        for path in gone {
            self.set_cloud(&path, None);
        }
        for file in files {
            let path = file.path.clone();
            self.set_cloud(&path, Some(file));
        }
    }

    /// `folder` holds these files and no others. Returns the paths that differ
    /// from before.
    pub(super) fn set_folder(&mut self, folder: &str, mut files: Vec<(String, Local)>) -> Vec<String> {
        files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let listed = |name: &str| files.binary_search_by(|f| (*f.0).cmp(name)).is_ok();
        let old = self.folders.get(folder);
        let mut changed: Vec<String> = (old.iter().flat_map(|old| old.rows.iter().map(|row| (old.name(row), &row.known))))
            .filter(|(name, known)| known.has(Side::Here) && !listed(name))
            .map(|(name, _)| join(folder, name))
            .collect();
        for path in &changed {
            self.set_here(path, None);
        }
        for (name, local) in files {
            let path = join(folder, &name);
            if self.set_here(&path, Some(local)) {
                changed.push(path);
            }
        }
        changed
    }

    /// Folders at or below `folder` with files here. "": all of them.
    pub fn folders_here(&self, folder: &str) -> Vec<String> {
        let inside = |name: &str| {
            folder.is_empty() || name.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        (self.folders.range::<str, _>((Bound::Included(folder), Bound::Unbounded)))
            .take_while(|(name, _)| name.starts_with(folder))
            .filter(|(name, rows)| inside(name) && rows.rows.iter().any(|row| row.known.has(Side::Here)))
            .map(|(name, _)| name.to_string())
            .collect()
    }

    /// Every folder on one side that holds a file `counts` accepts, and the
    /// folders above it.
    pub fn folders_with(&self, side: Side, counts: impl Fn(&str) -> bool) -> HashSet<String> {
        let mut found = HashSet::new();
        for (folder, rows) in self.folders.iter().filter(|(folder, _)| !folder.is_empty()) {
            if rows.rows.iter().any(|row| row.known.has(side) && counts(&join(folder, rows.name(row)))) {
                found.extend(folder.match_indices('/').map(|(i, _)| folder[..i].to_string()));
                found.insert(folder.to_string());
            }
        }
        found
    }

    /// Forget the synced and bucket side of some paths.
    pub fn forget(&mut self, gone: impl Fn(&str) -> bool) {
        let paths: Vec<String> = (self.rows())
            .filter(|(_, _, known)| known.synced().is_some() || known.has(Side::Cloud))
            .map(|(folder, name, _)| join(folder, name))
            .filter(|path| gone(path))
            .collect();
        for path in paths {
            self.update(&path, |entry| (entry.tip, entry.cloud) = (None, None));
        }
    }

    /// Files synced before.
    pub fn synced(&self) -> usize {
        self.rows().filter(|(_, _, known)| known.synced().is_some()).count()
    }

    pub fn has_clouds(&self) -> bool {
        self.rows().any(|(_, _, known)| known.has(Side::Cloud))
    }

    /// Count and bytes of the synced files on this computer, without the
    /// bucket-only ones a backup folder notes.
    pub fn on_disk(&self) -> (u64, u64) {
        (self.rows().filter_map(|(_, _, known)| known.synced()))
            .filter(|(_, mtime_ns)| *mtime_ns != 0)
            .fold((0, 0), |(n, bytes), (size, _)| (n + 1, bytes + size))
    }

    /// Paths that are not the same on both sides and in the state, sorted. In
    /// a backup folder a noted file is not here, and that is fine.
    pub fn unsettled(&self, backup: bool) -> Vec<String> {
        let settled = |known: &Known| match known {
            Known::Same { cloud, here, mtime_ns, .. } => *cloud && (*here || (backup && *mtime_ns == 0)),
            Known::Mixed(_) => false,
        };
        let mut paths: Vec<String> = (self.rows())
            .filter(|(_, _, known)| !settled(known))
            .map(|(folder, name, _)| join(folder, name))
            .collect();
        paths.sort_unstable();
        paths
    }

    /// Paths where the bucket differs from the last sync.
    pub fn cloud_differs(&self) -> impl Iterator<Item = String> + '_ {
        (self.rows())
            .filter(|(_, _, known)| match known {
                Known::Same { cloud, .. } => !cloud,
                Known::Mixed(entry) => {
                    entry.tip.as_ref().map(|t| &t.etag) != entry.cloud.as_ref().map(|c| &c.etag)
                        || super::newly_sent(entry.tip.as_ref(), entry.cloud.as_ref())
                }
            })
            .map(|(folder, name, _)| join(folder, name))
    }

    /// Files that are the same everywhere and have one of these MD5s.
    pub(super) fn copies_of(&self, md5s: &HashSet<String>) -> Vec<(String, String, Local)> {
        let wanted: HashSet<[u8; 16]> = md5s.iter().filter_map(|md5| md5_bytes(md5)).collect();
        (self.rows())
            .filter_map(|(folder, name, known)| match known {
                Known::Same { md5, size, mtime_ns, cloud: true, here: true } if *size > 0 && wanted.contains(md5) => {
                    let local = Local { size: *size, mtime_ns: *mtime_ns };
                    Some((hex::encode(md5), join(folder, name), local))
                }
                _ => None,
            })
            .collect()
    }
}

/// Written as a map from path to `Synced`.
impl Serialize for Table {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.rows().filter_map(|(folder, name, known)| Some((join(folder, name), known.tip()?))),
        )
    }
}

impl<'de> Deserialize<'de> for Table {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Tips;
        impl<'de> Visitor<'de> for Tips {
            type Value = Table;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("synced files by path")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Table, A::Error> {
                let mut table = Table::default();
                while let Some((path, tip)) = map.next_entry::<String, Synced>()? {
                    let (folder, name) = split(&path);
                    let known = Known::pack(Entry { tip: Some(tip), ..Entry::default() });
                    if !table.folders.contains_key(folder) {
                        table.folders.insert(folder.into(), Folder::default());
                    }
                    if let (Some(rows), Some(known)) = (table.folders.get_mut(folder), known) {
                        rows.insert(rows.rows.len(), name, known);
                    }
                }
                for folder in table.folders.values_mut() {
                    let Folder { rows, names, .. } = folder;
                    let name = |row: &Row| &names[row.at as usize..][..row.len as usize];
                    rows.sort_by(|a, b| name(a).cmp(name(b)));
                    rows.dedup_by(|a, b| name(a) == name(b));
                    folder.tidy();
                }
                Ok(table)
            }
        }
        deserializer.deserialize_map(Tips)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MD5: &str = "900150983cd24fb0d6963f7d28e17f72";

    fn tip(etag: &str) -> Synced {
        Synced { etag: etag.into(), size: 3, mtime_ns: 7, sent: None }
    }

    fn cloud(path: &str, etag: &str) -> RemoteFile {
        RemoteFile { path: path.into(), size: 3, etag: etag.into(), modified: "then".into(), sent: None }
    }

    fn packed(table: &Table, path: &str) -> bool {
        matches!(table.known(path), Some(Known::Same { .. }))
    }

    #[test]
    fn a_row_is_small() {
        assert!(std::mem::size_of::<Row>() <= 48, "{}", std::mem::size_of::<Row>());
    }

    #[test]
    fn each_side_reads_back_as_it_was_set() {
        let here = Local { size: 3, mtime_ns: 7 };
        for etag in [MD5, "odd", "900150983CD24FB0D6963F7D28E17F72", &format!("{MD5}-2")] {
            let mut table = Table::default();
            table.set_tip("a/b.txt", Some(tip(etag)));
            assert_eq!(table.tip("a/b.txt"), Some(tip(etag)));
            assert!(table.cloud("a/b.txt").is_none() && table.here("a/b.txt").is_none());
            table.set_cloud("a/b.txt", Some(cloud("a/b.txt", etag)));
            assert!(table.set_here("a/b.txt", Some(here)) && !table.set_here("a/b.txt", Some(here)));
            assert_eq!(packed(&table, "a/b.txt"), etag == MD5);
            let all = table.get("a/b.txt");
            assert_eq!((all.tip, all.here), (Some(tip(etag)), Some(here)));
            assert_eq!(all.cloud.map(|c| (c.path, c.etag)), Some(("a/b.txt".to_string(), etag.to_string())));
        }
    }

    #[test]
    fn a_change_on_one_side_leaves_the_others() {
        let mut table = Table::default();
        table.set_tip("b.txt", Some(tip(MD5)));
        table.set_clouds(vec![cloud("b.txt", MD5), cloud("new.txt", "e")]);
        table.set_here("b.txt", Some(Local { size: 3, mtime_ns: 7 }));
        assert_eq!(table.unsettled(false), ["new.txt"]);
        assert_eq!(table.cloud_differs().collect::<Vec<_>>(), ["new.txt"]);
        table.set_here("b.txt", Some(Local { size: 9, mtime_ns: 8 }));
        assert_eq!(table.unsettled(false), ["b.txt", "new.txt"]);
        assert_eq!((table.tip("b.txt"), table.cloud("b.txt").unwrap().size), (Some(tip(MD5)), 3));
        // A newer version in the bucket keeps its date: it may decide who wins.
        table.set_cloud("b.txt", Some(cloud("b.txt", "other")));
        assert_eq!(table.cloud("b.txt").unwrap().modified, "then");
        table.set_clouds(Vec::new());
        assert!(!table.has_clouds() && table.cloud("new.txt").is_none());
        assert_eq!(table.synced(), 1);
        table.set_tip("b.txt", None);
        table.set_here("b.txt", None);
        assert!(table.folders.is_empty());
    }

    #[test]
    fn a_folder_is_not_mixed_up_with_its_neighbours() {
        let mut table = Table::default();
        let local = Local { size: 1, mtime_ns: 1 };
        for path in ["a/x", "a/b/y", "a b/z", "ab/w", "top"] {
            table.set_here(path, Some(local));
        }
        assert_eq!(table.folders_here("a"), ["a", "a/b"]);
        assert_eq!(table.folders_here("").len(), 5);
        assert_eq!(table.set_folder("a", vec![("n".into(), local)]), ["a/x", "a/n"]);
        assert!(table.here("a/b/y").is_some() && table.here("a/x").is_none());
        let with = table.folders_with(Side::Here, |path| path != "ab/w");
        assert_eq!(with, ["a", "a/b", "a b"].map(String::from).into());
        assert!(table.folders_with(Side::Cloud, |_| true).is_empty());
    }

    #[test]
    fn names_stay_right_when_many_files_come_and_go() {
        let mut table = Table::default();
        let local = |size| Some(Local { size, mtime_ns: 1 });
        for i in 0..500u64 {
            table.set_here(&format!("d/{:03}.txt", i * 7 % 500), local(i * 7 % 500));
        }
        for i in (0..500).filter(|i| i % 5 != 0) {
            table.set_here(&format!("d/{i:03}.txt"), None);
        }
        table.set_here("d/é.txt", local(1000));
        assert!((0..500).all(|i| table.here(&format!("d/{i:03}.txt")) == local(i).filter(|_| i % 5 == 0)));
        assert_eq!((table.here("d/é.txt"), table.unsettled(false).len()), (local(1000), 101));
        let folder = &table.folders["d"];
        assert!(folder.names.len() < 1000 && folder.rows.is_sorted_by_key(|row| folder.name(row)));
    }

    #[test]
    fn the_saved_form_is_a_map_by_path_in_any_order() {
        let raw = format!(
            r#"{{"b/2":{{"etag":"{MD5}","size":3,"mtime_ns":7}},"z":{{"etag":"odd","size":3,"mtime_ns":7,"sent":"T1"}},"b/1":{{"etag":"{MD5}","size":3,"mtime_ns":7}}}}"#
        );
        let table: Table = serde_json::from_str(&raw).unwrap();
        assert_eq!((table.synced(), table.tip("b/1"), table.tip("b/2")), (3, Some(tip(MD5)), Some(tip(MD5))));
        assert_eq!(table.tip("z").unwrap().sent.as_deref(), Some("T1"));
        let again: serde_json::Value = serde_json::to_value(&table).unwrap();
        assert_eq!(again, serde_json::from_str::<serde_json::Value>(&raw).unwrap());
    }
}

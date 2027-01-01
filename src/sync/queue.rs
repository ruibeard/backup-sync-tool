//! Work that waits for a worker. The engine replaces the waiting work at every
//! plan; what a worker already took stays `busy` until the engine has seen its
//! result, and no plan touches a busy path.

use super::store::RANGED_MIN_BYTES;
use super::{lock, Download, Local, LocalMove, Upload};
use super::{BATCH_FILES, MOVE_BATCH_BYTES, MOVE_BATCH_FILES};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lane {
    /// Deletes and folder entries in the bucket, in order.
    Edit,
    /// Renames in the bucket.
    Rename,
    /// Copies from the bucket history.
    Lookup,
    Small,
    Big,
    Hash,
}

const LANES: usize = 6;
/// One worker takes only big files up to this size, so a few huge ones never
/// block the rest.
pub(super) const HUGE_BYTES: u64 = 512 * 1024 * 1024;

pub(super) enum Work {
    PutFolder(String),
    DropFolder(String),
    Delete(String),
    Rename { from: String, etag: String, upload: Upload },
    Lookup { etag: String, upload: Upload },
    Up(Upload),
    Down(Download),
    /// Place a file from the same bytes at another path here.
    Copy(LocalMove),
    Hash { rel: String, abs: PathBuf, local: Local },
}

pub(super) struct Task {
    pub work: Work,
    /// Higher goes first.
    pub rank: (u64, u64),
}

impl Task {
    /// The path it changes. Folders end in "/".
    pub fn key(&self) -> String {
        match &self.work {
            Work::PutFolder(rel) | Work::DropFolder(rel) => format!("{rel}/"),
            Work::Delete(rel) | Work::Hash { rel, .. } => rel.clone(),
            Work::Rename { upload, .. } | Work::Lookup { upload, .. } | Work::Up(upload) => upload.rel.clone(),
            Work::Down(d) => d.rel.clone(),
            Work::Copy(m) => m.download.rel.clone(),
        }
    }

    /// The other path it touches.
    pub fn other_key(&self) -> Option<&String> {
        match &self.work {
            Work::Rename { from, .. } => Some(from),
            Work::Copy(m) => Some(&m.from),
            _ => None,
        }
    }

    pub fn bytes(&self) -> u64 {
        match &self.work {
            Work::Rename { upload, .. } | Work::Lookup { upload, .. } | Work::Up(upload) => upload.local.size,
            Work::Down(d) => d.remote.size,
            Work::Copy(m) => m.from_local.size,
            Work::Hash { local, .. } => local.size,
            Work::PutFolder(_) | Work::DropFolder(_) | Work::Delete(_) => 0,
        }
    }

    pub fn lane(&self) -> Lane {
        match &self.work {
            Work::PutFolder(_) | Work::DropFolder(_) | Work::Delete(_) => Lane::Edit,
            Work::Rename { .. } => Lane::Rename,
            Work::Lookup { .. } => Lane::Lookup,
            Work::Hash { .. } => Lane::Hash,
            Work::Up(_) | Work::Down(_) | Work::Copy(_) => {
                if self.bytes() >= RANGED_MIN_BYTES { Lane::Big } else { Lane::Small }
            }
        }
    }

    /// Edits go in this order: a folder emptied here gets its entry before its
    /// last file leaves the bucket, so it never looks deleted.
    fn step(&self) -> u8 {
        match &self.work {
            Work::PutFolder(_) => 2,
            Work::Delete(_) => 1,
            _ => 0,
        }
    }
}

#[derive(Default)]
struct Inner {
    /// Sorted: the next one is last.
    lanes: [Vec<Task>; LANES],
    busy: HashSet<String>,
    /// Files with a worker, without the ones it only reads.
    running: u64,
    paused: bool,
    closed: bool,
}

#[derive(Default)]
pub(super) struct Queue {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Queue {
    /// Replace everything that waits. Paths a worker has are left out.
    pub fn replace(&self, tasks: Vec<Task>) {
        let mut inner = lock(&self.inner);
        let mut lanes: [Vec<Task>; LANES] = Default::default();
        for task in tasks {
            let taken = inner.busy.contains(&task.key())
                || task.other_key().is_some_and(|key| inner.busy.contains(key));
            if !taken {
                lanes[task.lane() as usize].push(task);
            }
        }
        for lane in &mut lanes {
            lane.sort_by_key(|task| (task.step(), task.rank));
        }
        inner.lanes = lanes;
        drop(inner);
        self.changed.notify_all();
    }

    /// Wait for work in `lane`. `None`: the engine stops. `max_bytes` leaves
    /// bigger files to the other workers of the lane.
    pub fn take(&self, lane: Lane, max_bytes: u64) -> Option<Vec<Task>> {
        let mut inner = lock(&self.inner);
        loop {
            if inner.closed {
                return None;
            }
            let Inner { lanes, busy, paused, running, .. } = &mut *inner;
            let waiting = &mut lanes[lane as usize];
            let next = waiting.iter().rposition(|task| task.bytes() <= max_bytes);
            // Reading files needs no server.
            if let Some(next) = next.filter(|_| !*paused || lane == Lane::Hash) {
                let mut batch = vec![waiting.remove(next)];
                if matches!(lane, Lane::Edit | Lane::Rename | Lane::Lookup) {
                    let (files, kind) = match lane {
                        Lane::Edit => (BATCH_FILES, batch[0].step()),
                        _ => (MOVE_BATCH_FILES, batch[0].step()),
                    };
                    let mut bytes = batch[0].bytes();
                    while let Some(task) = waiting.last() {
                        bytes += task.bytes();
                        if batch.len() == files || bytes > MOVE_BATCH_BYTES || task.step() != kind {
                            break;
                        }
                        batch.extend(waiting.pop());
                    }
                }
                if lane != Lane::Hash {
                    *running += batch.len() as u64;
                }
                for task in &batch {
                    busy.insert(task.key());
                    busy.extend(task.other_key().cloned());
                }
                return Some(batch);
            }
            inner = self.changed.wait(inner).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// The engine has recorded the result.
    pub fn release(&self, task: &Task) {
        let mut inner = lock(&self.inner);
        inner.busy.remove(&task.key());
        if task.lane() != Lane::Hash {
            inner.running = inner.running.saturating_sub(1);
        }
        if let Some(key) = task.other_key() {
            inner.busy.remove(key);
        }
    }

    pub fn running_files(&self) -> u64 {
        lock(&self.inner).running
    }

    pub fn busy(&self) -> HashSet<String> {
        lock(&self.inner).busy.clone()
    }

    pub fn is_busy(&self, key: &str) -> bool {
        lock(&self.inner).busy.contains(key)
    }

    /// Nothing waits and nothing runs.
    pub fn is_empty(&self) -> bool {
        let inner = lock(&self.inner);
        inner.busy.is_empty() && inner.lanes.iter().all(Vec::is_empty)
    }

    pub fn pause(&self, on: bool) {
        lock(&self.inner).paused = on;
        self.changed.notify_all();
    }

    pub fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.closed = true;
        inner.lanes = Default::default();
        drop(inner);
        self.changed.notify_all();
    }

    /// Look at the waiting work, the next one first in each lane.
    pub fn look(&self, mut f: impl FnMut(&Task)) {
        let inner = lock(&self.inner);
        for lane in &inner.lanes {
            lane.iter().rev().for_each(&mut f);
        }
    }

    /// Paths of the next small files `pick` wants, to sign their URLs together.
    pub fn upcoming(&self, max: usize, pick: impl Fn(&Task) -> Option<&String>) -> Vec<String> {
        let inner = lock(&self.inner);
        (inner.lanes[Lane::Small as usize].iter().rev())
            .take(max * 4)
            .filter_map(pick)
            .take(max)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(rel: &str, size: u64, rank: (u64, u64)) -> Task {
        let local = Local { size, mtime_ns: 1 };
        Task { work: Work::Up(Upload { rel: rel.into(), abs: PathBuf::new(), local }), rank }
    }

    fn names(batch: Option<Vec<Task>>) -> Vec<String> {
        batch.unwrap().iter().map(Task::key).collect()
    }

    #[test]
    fn newest_work_goes_first_and_busy_paths_wait() {
        let queue = Queue::default();
        queue.replace(vec![up("old", 1, (1, 9)), up("older", 1, (1, 2))]);
        assert_eq!(names(queue.take(Lane::Small, u64::MAX)), ["old"]);
        // A later change passes the backlog; what runs is not queued twice.
        queue.replace(vec![up("older", 1, (1, 2)), up("old", 1, (1, 9)), up("urgent", 1, (2, 0))]);
        assert_eq!(names(queue.take(Lane::Small, u64::MAX)), ["urgent"]);
        assert_eq!(names(queue.take(Lane::Small, u64::MAX)), ["older"]);
        assert!(!queue.is_empty());
        for rel in ["old", "older", "urgent"] {
            queue.release(&up(rel, 1, (0, 0)));
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn huge_files_leave_one_worker_free() {
        let queue = Queue::default();
        queue.replace(vec![up("huge", HUGE_BYTES * 3, (5, 0)), up("big", RANGED_MIN_BYTES, (1, 0))]);
        assert_eq!(names(queue.take(Lane::Big, HUGE_BYTES)), ["big"]);
        assert_eq!(names(queue.take(Lane::Big, u64::MAX)), ["huge"]);
    }

    #[test]
    fn a_folder_entry_goes_up_before_files_are_deleted() {
        let queue = Queue::default();
        let task = |work| Task { work, rank: (1, 0) };
        queue.replace(vec![
            task(Work::DropFolder("gone".into())),
            task(Work::Delete("d/a.txt".into())),
            task(Work::PutFolder("d".into())),
            task(Work::Delete("d/b.txt".into())),
        ]);
        assert_eq!(names(queue.take(Lane::Edit, u64::MAX)), ["d/"]);
        assert_eq!(names(queue.take(Lane::Edit, u64::MAX)).len(), 2);
        assert_eq!(names(queue.take(Lane::Edit, u64::MAX)), ["gone/"]);
    }

    #[test]
    fn paused_work_waits_and_close_ends_the_workers() {
        let queue = Queue::default();
        queue.replace(vec![up("a", 1, (1, 0))]);
        queue.pause(true);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| queue.take(Lane::Small, u64::MAX).is_none());
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!worker.is_finished());
            queue.close();
            assert!(worker.join().unwrap());
        });
    }
}

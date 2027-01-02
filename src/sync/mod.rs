//! In-process sync engine. The bucket is the file index.
//!
//! Each round lists the customer folder (one call), compares it and the local
//! folder with what this device last synced, and moves only what differs:
//! parallel streaming PUT/GET/DELETE on presigned URLs that Laravel signs.
//! The server keeps no file records, so nothing can drift from the bucket.
//!
//! Files are stored whole under their real name and path. The device holds no
//! store keys.

mod badges;
mod client;
mod engine;
mod folders;
mod ignore;
mod index;
mod pool;
mod queue;
mod state;
mod store;
mod table;
mod watch;

use crate::app::{Activity, AppCommand, Direction, EngineState, EngineStatus, Transfer};
use crate::config::{self, Config};
use crate::logs;
use badges::Badges;
use client::{ApiError, Method, RemoteFile, SyncApiClient};
use ignore::Ignore;
use state::{state_path, SyncState, Synced};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};
use store::{hash_file, FileStore, MAX_FILE_BYTES};
use table::Entry;

/// Temp files (downloads in progress) end with this.
const TEMP_SUFFIX: &str = ".bst-tmp";

/// Endings of files that are still being written, ours first. The program
/// gives the file its real name when it is complete, and that one syncs.
const UNFINISHED: &[&str] = &[TEMP_SUFFIX, ".tmp", ".crdownload", ".part", ".partial"];

/// Names that never sync: OS files, and the folders where Google Drive and
/// Dropbox keep pieces of files they are still moving.
const IGNORED_NAMES: &[&str] = &[
    ".DS_Store",
    ".localized",
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    ".TemporaryItems",
    "Icon\r",
    "Thumbs.db",
    "desktop.ini",
    "$RECYCLE.BIN",
    ".tmp.driveupload",
    ".tmp.drivedownload",
    ".dropbox.cache",
];

/// True for unfinished files, lock files and OS junk. Scan, watcher and pull
/// all skip them.
fn is_ignored(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    UNFINISHED.iter().any(|end| lower.ends_with(end))
        || name.starts_with("._")
        || name.starts_with("~$")
        || name.starts_with(".~lock.")
        || IGNORED_NAMES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// True when any segment of a relative path is ignored.
fn is_ignored_path(rel: &str) -> bool {
    rel.split('/').any(is_ignored)
}

/// Quiet wait between two listings. A sync folder looks often, for changes
/// from other devices; a backup folder only receives uploads from the site.
const SYNC_POLL: Duration = Duration::from_secs(4);
const BACKUP_POLL: Duration = Duration::from_secs(60);
const MAX_POLL: Duration = Duration::from_secs(120);
/// With a list of changes the whole bucket is only listed this often, in case
/// something changed without being told.
const SAFETY_POLL: Duration = Duration::from_secs(15 * 60);
/// Wait between two questions for changes: short while something happens here
/// or elsewhere, longer after that, to spare the server.
const CHANGES_POLL: Duration = Duration::from_millis(250);
const QUIET_CHANGES_POLL: Duration = Duration::from_secs(1);
const AT_WORK: Duration = Duration::from_secs(5 * 60);
const BACKUP_CHANGES_POLL: Duration = Duration::from_secs(10);
/// How often folders that can't be read are tried again.
const UNREADABLE_RESCAN: Duration = Duration::from_secs(300);
const ERROR_BACKOFF: Duration = Duration::from_secs(5);
const TRANSFER_WORKERS: usize = 8;
/// Files below `store::RANGED_MIN_BYTES` (photos, documents) run 32 at a time:
/// they spend most of their time waiting on the server, not on bandwidth.
const SMALL_WORKERS: usize = 32;
/// Big files (videos, models, archives) run 2 at a time: they share one
/// line and each already moves in parallel parts, so each file finishes
/// sooner and an interruption loses at most two.
const BIG_WORKERS: usize = 2;
const HASH_WORKERS: usize = 4;
/// Files per signing request (server cap is 500).
const BATCH_FILES: usize = 200;
/// One `sync/move` call: the server copies these inside the store. The
/// byte cap keeps each call well under proxy timeouts.
const MOVE_BATCH_FILES: usize = 100;
const MOVE_BATCH_BYTES: u64 = 1024 * 1024 * 1024;
/// New files from this size up are first looked up in the bucket history
/// by MD5: a file moved or put back while the app was off is copied there,
/// not uploaded. Smaller files upload faster than the lookup.
const REUSE_MIN_BYTES: u64 = 256 * 1024;
/// Extra attempts for one file PUT/GET before it counts as failed.
const TRANSFER_RETRIES: u32 = 2;
/// How often the UI gets live progress while files move.
const PROGRESS_TICK: Duration = Duration::from_secs(1);
/// Speed is the average over this window.
const RATE_WINDOW: Duration = Duration::from_secs(5);
/// Activity lists each file up to this count, then one summary line.
const MAX_ACTIVITY_LINES: usize = 10;

/// Lock, also when another thread panicked while it held the lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Held while an engine runs. A new engine waits here until the one before it
/// has ended, so two never work on the same folder.
static RUNNING: Mutex<()> = Mutex::new(());

/// Status messages to the app, until the engine is stopped. A stopped engine
/// may still finish a request; the window must not hear from it any more.
#[derive(Clone)]
struct Outbox(Arc<Mutex<Option<Sender<AppCommand>>>>);

impl Outbox {
    fn new(tx: Sender<AppCommand>) -> Self {
        Self(Arc::new(Mutex::new(Some(tx))))
    }

    fn send(&self, command: AppCommand) {
        if let Some(tx) = &*lock(&self.0) {
            let _ = tx.send(command);
        }
    }

    fn close(&self) {
        lock(&self.0).take();
    }
}

pub struct SyncEngine {
    stop: Arc<AtomicBool>,
    outbox: Outbox,
    handle: Option<JoinHandle<()>>,
    /// Closed once the state is saved.
    saved: Receiver<()>,
}

/// Remove the per-device last-synced state file (called on disconnect).
pub fn remove_state(device_uuid: &str) {
    badges::clear();
    let uuid = device_uuid.trim();
    if !uuid.is_empty() {
        let _ = fs::remove_file(state_path(uuid));
    }
}

/// Tell the server a pairing is no longer used. Best effort, in the background:
/// being offline must not block Disconnect or a new pairing.
pub fn revoke_pairing(pair_api_base: &str, device_token: String) {
    if device_token.is_empty() {
        return;
    }
    let api = SyncApiClient::new(pair_api_base, &device_token);
    thread::spawn(move || match api.disconnect() {
        // Auth: the server had already revoked it.
        Ok(()) | Err(ApiError::Auth(_)) => logs::append("Old pairing revoked on the server."),
        Err(err) => logs::append(&format!("Old pairing not revoked on the server: {err}")),
    });
}

impl SyncEngine {
    pub fn start(cfg: Config, status: Sender<AppCommand>) -> Result<Self, String> {
        if !config::is_paired(&cfg) {
            return Err("Not paired.".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let outbox = Outbox::new(status);
        let reporter = Reporter::new(outbox.clone());
        let (saving, saved) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("file-sync".into())
            .spawn(move || {
                let _running = lock(&RUNNING);
                if stop_thread.load(Ordering::Acquire) {
                    return;
                }
                let device_uuid = cfg.device_uuid.clone();
                run_loop(cfg, stop_thread, reporter, saving);
                // Disconnected while the last round ended: it saved the state again.
                if config::load().device_uuid != device_uuid {
                    remove_state(&device_uuid);
                }
            })
            .map_err(|e| format!("Could not start sync thread: {e}"))?;
        Ok(Self {
            stop,
            outbox,
            handle: Some(handle),
            saved,
        })
    }

    /// Stop without waiting: a request or a folder scan under way can take
    /// minutes, and this runs on the window's thread.
    pub fn stop(mut self) {
        self.handle = None;
    }
}

/// Dropped without `stop` (the app quits): wait until the state is saved, not
/// until every request has its answer.
impl Drop for SyncEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.outbox.close();
        if self.handle.take().is_some() {
            let _ = self.saved.recv();
        }
    }
}

/// Sends engine status to the shared app controller (both UIs render it).
struct Reporter {
    tx: Outbox,
    last: Option<EngineStatus>,
    last_size: Option<(u64, u64)>,
    last_upload_only: Option<bool>,
    badges: Arc<Badges>,
}

impl Reporter {
    fn new(tx: Outbox) -> Self {
        Self {
            tx,
            last: None,
            last_size: None,
            last_upload_only: None,
            badges: Arc::default(),
        }
    }

    /// For the workers: activity lines and file marks, no status.
    fn for_workers(&self) -> Self {
        Self { badges: Arc::clone(&self.badges), ..Self::new(self.tx.clone()) }
    }

    /// True when the window last showed "All synced".
    fn shows_idle(&self) -> bool {
        self.last.is_some_and(|s| s.state == EngineState::Idle)
    }

    fn status(&mut self, next: EngineStatus) {
        if self.last.replace(next) != Some(next) {
            self.tx.send(AppCommand::EngineStatus(next));
        }
    }

    /// A state with nothing to move.
    fn state(&mut self, state: EngineState) {
        self.status(EngineStatus { state, ..Default::default() });
    }

    /// One activity line. Safe to call from transfer workers.
    fn line(&self, activity: Activity) {
        self.tx.send(AppCommand::Activity(activity));
    }

    fn file(&self, dir: Direction, done: bool, path: &str) {
        self.line(Activity::File { dir, done, path: path.into() });
    }

    /// Finished paths: one line each, or one summary line when there are many.
    fn finished(&self, dir: Direction, paths: &[String]) {
        if paths.len() > MAX_ACTIVITY_LINES {
            return self.file(dir, true, &format!("{} files", paths.len()));
        }
        for path in paths {
            self.file(dir, true, path);
        }
    }

    /// Files and bytes in the folder, sent only when they change.
    fn folder_size(&mut self, state: &SyncState) {
        let size = state.files.on_disk();
        if self.last_size == Some(size) {
            return;
        }
        self.last_size = Some(size);
        self.tx.send(AppCommand::FolderSize {
            files: size.0,
            bytes: size.1,
        });
    }

    /// Whether this is a backup folder, sent only when it changes.
    fn upload_only(&mut self, on: bool) {
        if self.last_upload_only.replace(on) != Some(on) {
            self.tx.send(AppCommand::UploadOnly(on));
        }
    }

    /// The pairing does not work any more.
    fn failed(&mut self) {
        self.last = None;
        self.tx.send(AppCommand::EngineFailed);
    }
}

struct Ctx<'a> {
    root: PathBuf,
    api: SyncApiClient,
    store: FileStore,
    /// Paths already logged as too large, so scans do not repeat the line.
    oversize_logged: Mutex<HashSet<String>>,
    stop: &'a AtomicBool,
    /// New paths whose server-side move failed or found no stored copy:
    /// they upload, and are not asked again until the app restarts.
    move_failed: Mutex<HashSet<String>>,
    /// New paths that could not be placed from a file here: they download.
    copy_failed: Mutex<HashSet<String>>,
    /// Renames the server refused, old path to new path: the old object stays
    /// until the file is uploaded under its new path.
    held_deletes: Mutex<HashMap<String, String>>,
    /// Folders gone from the bucket that still hold something this app never
    /// syncs: kept here, and no reason for another plan.
    stuck_folders: Mutex<HashSet<String>>,
    /// MD5 of files that wait for their turn, so each is read once.
    hashes: Mutex<HashMap<String, (Local, String)>>,
}

impl<'a> Ctx<'a> {
    fn new(root: PathBuf, api: SyncApiClient, store: FileStore, stop: &'a AtomicBool) -> Self {
        Self {
            root,
            api,
            store,
            oversize_logged: Mutex::default(),
            stop,
            move_failed: Mutex::default(),
            copy_failed: Mutex::default(),
            held_deletes: Mutex::default(),
            stuck_folders: Mutex::default(),
            hashes: Mutex::default(),
        }
    }

    /// The MD5 of a file, from the last read when the file did not change.
    fn known_hash(&self, rel: &str, local: Local) -> Option<String> {
        (lock(&self.hashes).get(rel))
            .filter(|(at, _)| *at == local)
            .map(|(_, md5)| md5.clone())
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// A long list or a burst of files takes memory for a moment. Give it back to
/// the system, which the allocator does not do by itself.
fn give_back_memory() {
    #[cfg(target_os = "macos")]
    unsafe {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
    #[cfg(windows)]
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetProcessHeap() -> *mut std::ffi::c_void;
            fn HeapCompact(heap: *mut std::ffi::c_void, flags: u32) -> usize;
            fn HeapSetInformation(heap: *mut std::ffi::c_void, class: i32, info: *const u32, len: usize) -> i32;
        }
        // HeapOptimizeResources, version 1. Windows 7 says no, and that is fine.
        const OPTIMIZE: i32 = 3;
        let info = [1u32, 0];
        HeapSetInformation(std::ptr::null_mut(), OPTIMIZE, info.as_ptr(), std::mem::size_of_val(&info));
        HeapCompact(GetProcessHeap(), 0);
    }
}

/// The wait before the next listing. A slow listing (a big folder) is asked
/// for less often, so listing takes at most about a quarter of the time.
fn poll_wait(backup: bool, listing: Duration) -> Duration {
    let base = if backup { BACKUP_POLL } else { SYNC_POLL };
    base.max(listing * 3).min(MAX_POLL)
}

fn run_loop(cfg: Config, stop: Arc<AtomicBool>, mut reporter: Reporter, saving: Sender<()>) {
    let device_token = match crate::secret::decrypt(&cfg.device_token_enc) {
        Ok(v) => v,
        Err(err) => {
            logs::append(&format!("sync: device token decrypt failed: {err}"));
            reporter.failed();
            return;
        }
    };

    let state_path = state_path(&cfg.device_uuid);
    let ctx = Ctx::new(
        PathBuf::from(cfg.watch_folder.trim()),
        SyncApiClient::new(&cfg.pair_api_base, &device_token),
        FileStore::new().with_stop(Arc::clone(&stop)),
        &stop,
    );

    // No download runs yet: temp files here are left from a killed app.
    remove_stale_temps(&ctx.root);
    let mut state = SyncState::load_for(&state_path, &ctx.root.to_string_lossy());
    reporter.badges.clear_unless(&state.root);
    reporter.folder_size(&state);
    let mut saving = Some(saving);
    let mut save = |state: &SyncState| {
        if let Err(err) = state.save(&state_path) {
            logs::append(&format!("sync: state save failed: {err}"));
        }
        // The last save: the app may quit now.
        if stop.load(Ordering::Acquire) {
            saving.take();
        }
    };
    if let Err(err) = engine::run(&ctx, &mut state, &mut reporter, false, &mut save) {
        logs::append(&format!("sync: auth error: {err}"));
        badges::clear();
        reporter.failed();
    }
}

/// Local file facts taken during the scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Local {
    size: u64,
    mtime_ns: u64,
}

impl Local {
    fn read(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        Ok(Self {
            size: meta.len(),
            mtime_ns: modified.map_or(0, |d| d.as_nanos() as u64),
        })
    }

    /// The state entry once the bucket holds these bytes.
    fn synced(self, etag: impl Into<String>) -> Synced {
        Synced {
            etag: etag.into(),
            size: self.size,
            mtime_ns: self.mtime_ns,
            sent: None,
        }
    }

    /// The state entry for a bucket file this device has dealt with.
    fn received(self, remote: &RemoteFile) -> Synced {
        Synced {
            sent: remote.sent.clone(),
            ..self.synced(&*remote.etag)
        }
    }
}

/// What to do with one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Skip,
    Upload,
    Download,
    DeleteRemote,
    DeleteLocal,
    /// Neither side has the file any more.
    Forget,
    /// Backup folder: take the bucket object as synced without moving bytes.
    Record,
    /// Both sides have it: hash the local file. Equal bytes just update the
    /// state; different bytes take `if_different`.
    Compare(Different),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Different {
    /// Only the local side changed.
    Upload,
    /// Both sides changed (or the file is new to this device): newer wins.
    NewerWins,
}

/// Three-way compare of one path: local file, bucket object and the state
/// from the last sync. `keep_local` stops "gone from the bucket" from
/// deleting local files (an empty listing that follows a full one).
fn decide(
    tip: Option<&Synced>,
    local: Option<Local>,
    remote: Option<&RemoteFile>,
    keep_local: bool,
) -> Decision {
    let local_changed = |t: &Synced, l: Local| (l.size, l.mtime_ns) != (t.size, t.mtime_ns);
    match (local, remote, tip) {
        (Some(_), Some(_), None) => Decision::Compare(Different::NewerWins),
        (Some(l), Some(r), Some(t)) => match (local_changed(t, l), r.etag != t.etag) {
            (false, false) => Decision::Skip,
            (false, true) => Decision::Download,
            (true, false) => Decision::Compare(Different::Upload),
            (true, true) => Decision::Compare(Different::NewerWins),
        },
        (Some(_), None, None) => Decision::Upload,
        (Some(l), None, Some(t)) => {
            if local_changed(t, l) || keep_local {
                Decision::Upload
            } else {
                Decision::DeleteLocal
            }
        }
        (None, Some(_), None) => Decision::Download,
        (None, Some(r), Some(t)) => {
            // Mtime 0: noted by a backup folder, never here, so not deleted here.
            if r.etag == t.etag && t.mtime_ns != 0 {
                Decision::DeleteRemote
            } else {
                Decision::Download
            }
        }
        (None, None, Some(_)) => Decision::Forget,
        (None, None, None) => Decision::Skip,
    }
}

/// True when the site has an upload of this file that this device has not
/// received yet.
fn newly_sent(tip: Option<&Synced>, remote: Option<&RemoteFile>) -> bool {
    remote.is_some_and(|r| r.sent.is_some() && tip.is_none_or(|t| t.sent != r.sent))
}

/// A backup folder uploads: what the bucket has that this device lacks is
/// noted, not downloaded; a local delete leaves the bucket copy; a file gone
/// from the bucket uploads again; a changed local file always uploads. Only a
/// new upload from the site comes down, once.
fn backup_only(decision: Decision, newly_sent: bool) -> Decision {
    match decision {
        Decision::Skip | Decision::Download | Decision::DeleteRemote if newly_sent => {
            Decision::Download
        }
        Decision::Download | Decision::DeleteRemote => Decision::Record,
        Decision::DeleteLocal => Decision::Upload,
        Decision::Compare(Different::NewerWins) => Decision::Compare(Different::Upload),
        other => other,
    }
}

/// True when the listing differs from the state: a quiet round then has
/// something to do even without a local change.
fn remote_differs(state: &SyncState, unreadable: &BTreeMap<String, String>) -> bool {
    state.files.cloud_differs().any(|path| !under(&path, unreadable))
}

/// True when the path, or a folder above it, could not be read.
fn under(rel: &str, unreadable: &BTreeMap<String, String>) -> bool {
    !unreadable.is_empty()
        && (unreadable.contains_key(rel)
            || rel.match_indices('/').any(|(i, _)| unreadable.contains_key(&rel[..i])))
}

#[derive(Debug, Clone)]
struct Upload {
    rel: String,
    abs: PathBuf,
    local: Local,
}

struct Download {
    rel: String,
    remote: RemoteFile,
    /// Local file seen at plan time. A change before the rename cancels it.
    local: Option<Local>,
    /// The local file has an older edit the bucket never held.
    keep_loser: bool,
}

/// This device renamed `from` to `upload.rel`: the server copies the object
/// instead of the device uploading the bytes again. With no `from`, the
/// server copies any stored version with the same MD5, if it has one.
struct RemoteMove {
    from: Option<String>,
    /// The bucket ETag of `from`; the bytes of the new path have this MD5.
    etag: String,
    upload: Upload,
}

/// A new bucket file that this device already holds at `from` with the same
/// bytes: rename or copy it on disk instead of downloading it.
struct LocalMove {
    from: String,
    from_local: Local,
    /// Rename when `from` is gone from the bucket; copy when it stays.
    rename: bool,
    download: Download,
}

#[derive(Default)]
struct Plan {
    uploads: Vec<Upload>,
    downloads: Vec<Download>,
    remote_deletes: Vec<String>,
    local_deletes: Vec<String>,
    remote_moves: Vec<RemoteMove>,
    local_moves: Vec<LocalMove>,
    /// Files to read first: what to do with them depends on their MD5.
    to_hash: Vec<String>,
}

/// Bytes per second between the oldest and newest sample.
fn transfer_rate(samples: &VecDeque<(Instant, u64)>) -> u64 {
    match (samples.front(), samples.back()) {
        (Some(first), Some(last)) if last.0 > first.0 => {
            let secs = last.0.duration_since(first.0).as_secs_f64();
            (last.1.saturating_sub(first.1) as f64 / secs) as u64
        }
        _ => 0,
    }
}

/// Keep an object in the bucket while its file still waits to go up under a
/// new path: the bucket always holds one of them.
fn hold_deletes(plan: &mut Plan, busy: &HashSet<String>, held: &mut HashMap<String, String>) {
    if held.is_empty() {
        return;
    }
    let waiting: HashSet<&String> =
        plan.uploads.iter().map(|u| &u.rel).chain(&plan.to_hash).chain(busy).collect();
    held.retain(|_, to| waiting.contains(to));
    plan.remote_deletes.retain(|from| !held.contains_key(from));
}

/// Delete files here that were deleted elsewhere. Returns the deleted ones,
/// and the ones that stay for now.
fn delete_local_all(ctx: &Ctx, state: &mut SyncState, paths: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut removed, mut kept) = (Vec::new(), Vec::new());
    for rel in paths {
        // Edited since the plan was made: not the file that was deleted
        // elsewhere. The next plan sees the edit and uploads it.
        let now = safe_join(&ctx.root, rel).and_then(|abs| Local::read(&abs));
        let edited = now.is_ok_and(|now| {
            (state.files.tip(rel))
                .is_none_or(|tip| (tip.size, tip.mtime_ns) != (now.size, now.mtime_ns))
        });
        let result = if edited {
            Err("changed while it was being deleted".to_string())
        } else {
            remove_local_file(&ctx.root, rel)
        };
        match result {
            Ok(()) => {
                state.files.set_tip(rel, None);
                removed.push(rel.clone());
            }
            Err(err) => {
                logs::append(&format!("sync: keep {rel}: {err}"));
                kept.push(rel.clone());
            }
        }
    }
    (removed, kept)
}

/// Decide every path. Paths that only need a state update are applied here.
#[allow(clippy::too_many_arguments)]
fn make_plan(
    ctx: &Ctx,
    state: &mut SyncState,
    unreadable: &BTreeMap<String, String>,
    ignore: &Ignore,
    busy: &HashSet<String>,
    backup: bool,
    noted: &mut Vec<String>,
    skipped: &mut HashSet<String>,
) -> Plan {
    let keep_local = !state.files.has_clouds() && state.files.synced() > 0;

    let mut plan = Plan::default();
    // Files this device holds unchanged, by bucket ETag: a new bucket file
    // with the same bytes is placed from them instead of downloaded.
    let mut sources: HashMap<String, Vec<(String, Local, bool)>> = HashMap::new();
    // A worker has it. And not seen is not the same as deleted.
    let hands_off = |rel: &str| busy.contains(rel) || under(rel, unreadable);
    for rel in state.files.unsettled(backup) {
        if let Some(ignored) = ignore.matched(&rel) {
            skipped.insert(ignored.to_string());
            continue;
        }
        if hands_off(&rel) {
            continue;
        }
        let Entry { tip, cloud, here: local } = state.files.get(&rel);
        if local.is_some_and(|local| local.size > MAX_FILE_BYTES) {
            if lock(&ctx.oversize_logged).insert(rel.clone()) {
                logs::append(&format!("sync: skip {rel}: larger than 5 GiB"));
            }
            continue;
        }
        let mut decision = decide(tip.as_ref(), local, cloud.as_ref(), keep_local);
        if backup {
            decision = backup_only(decision, newly_sent(tip.as_ref(), cloud.as_ref()));
        }
        if let (Some(t), Some(l), Decision::Skip | Decision::DeleteLocal) = (&tip, local, decision) {
            if is_md5_etag(&t.etag) && t.size > 0 {
                let rename = decision == Decision::DeleteLocal;
                sources
                    .entry(t.etag.to_ascii_lowercase())
                    .or_default()
                    .push((rel.clone(), l, rename));
            }
        }
        let upload = |rel: String| {
            let (local, abs) = (local?, safe_join(&ctx.root, &rel).ok()?);
            Some(Upload { rel, abs, local })
        };
        match decision {
            Decision::Skip => {}
            Decision::Upload => plan.uploads.extend(upload(rel)),
            Decision::Download => {
                plan.downloads.extend(cloud.map(|remote| Download { remote, rel, local, keep_loser: false }));
            }
            Decision::DeleteRemote => plan.remote_deletes.push(rel),
            Decision::DeleteLocal => plan.local_deletes.push(rel),
            Decision::Record => {
                let Some(r) = cloud else { continue };
                let note = local
                    .unwrap_or(Local { size: r.size, mtime_ns: 0 })
                    .received(&r);
                if tip.as_ref() != Some(&note) {
                    state.files.set_tip(&rel, Some(note));
                    noted.push(rel);
                }
            }
            Decision::Forget => {
                state.files.set_tip(&rel, None);
                noted.push(rel);
            }
            Decision::Compare(different) => {
                let (Some(l), Some(r)) = (local, cloud) else { continue };
                let Some(md5) = ctx.known_hash(&rel, l) else {
                    plan.to_hash.push(rel);
                    continue;
                };
                if md5.eq_ignore_ascii_case(&r.etag) {
                    // Same bytes on both sides: only remember it.
                    state.files.set_tip(&rel, Some(l.received(&r)));
                    noted.push(rel);
                    continue;
                }
                let upload_wins = match different {
                    Different::Upload => true,
                    // Last writer wins: the file with the later mtime.
                    Different::NewerWins => parse_rfc3339_ns(&r.modified)
                        .is_none_or(|remote_ns| l.mtime_ns > remote_ns),
                };
                if upload_wins {
                    plan.uploads.extend(upload(rel));
                } else {
                    plan.downloads.push(Download {
                        remote: r,
                        rel,
                        local,
                        keep_loser: true,
                    });
                }
            }
        }
    }

    let failed = lock(&ctx.copy_failed).clone();
    let (download, place) = plan.downloads.into_iter().partition(|d| failed.contains(&d.rel));
    plan.downloads = place;
    let wanted: HashSet<String> = (plan.downloads.iter())
        .filter(|d| d.local.is_none())
        .map(|d| d.remote.etag.to_ascii_lowercase())
        .collect();
    if !wanted.is_empty() {
        for (md5, rel, local) in state.files.copies_of(&wanted) {
            if !hands_off(&rel) && ignore.matched(&rel).is_none() {
                sources.entry(md5).or_default().push((rel, local, false));
            }
        }
    }
    pair_local_moves(&mut plan, sources);
    plan.downloads.extend::<Vec<Download>>(download);

    // New local files that may be renamed bucket files need their MD5 first.
    let mut hashed = Vec::new();
    let mut unread = HashMap::new();
    for (rel, size) in remote_move_candidates(ctx, state, &plan) {
        match state.files.here(&rel).and_then(|local| ctx.known_hash(&rel, local)) {
            Some(md5) => hashed.push(((rel, size), Ok(md5))),
            None => {
                unread.insert(rel, size);
            }
        }
    }
    pair_remote_moves(state, &mut plan, hashed.into_iter());
    if !unread.is_empty() {
        // One of these may be the file that seems deleted: wait for the answer.
        let sizes: HashSet<u64> = unread.values().copied().collect();
        plan.remote_deletes
            .retain(|rel| !state.files.tip(rel).is_some_and(|t| sizes.contains(&t.size)));
        plan.uploads.retain(|u| !unread.contains_key(&u.rel));
        plan.to_hash.extend(unread.into_keys());
    }
    plan
}

/// Turn downloads into local renames or copies when this device already
/// holds the same bytes (same ETag, same size) at another path. A folder
/// moved on another device then costs no download here.
fn pair_local_moves(plan: &mut Plan, mut sources: HashMap<String, Vec<(String, Local, bool)>>) {
    if sources.is_empty() {
        return;
    }
    let mut renamed = HashSet::new();
    let mut downloads = Vec::new();
    for d in std::mem::take(&mut plan.downloads) {
        // Only new paths: an existing local file is a real edit.
        let found = match d.local {
            None => sources
                .get_mut(&d.remote.etag.to_ascii_lowercase())
                .and_then(|list| {
                    // Prefer a file that left the bucket: rename it. Each
                    // renamed file is used once; a kept file can feed copies.
                    let fits = |(from, l, rename): &(String, Local, bool)| {
                        l.size == d.remote.size && !(*rename && renamed.contains(from))
                    };
                    let i = list
                        .iter()
                        .position(|s| s.2 && fits(s))
                        .or_else(|| list.iter().position(fits))?;
                    let (from, l, rename) = list[i].clone();
                    if rename {
                        renamed.insert(from.clone());
                    }
                    Some((from, l, rename))
                }),
            Some(_) => None,
        };
        match found {
            Some((from, from_local, rename)) => plan.local_moves.push(LocalMove {
                from,
                from_local,
                rename,
                download: d,
            }),
            None => downloads.push(d),
        }
    }
    plan.downloads = downloads;
    plan.local_deletes.retain(|rel| !renamed.contains(rel));
}

/// Uploads of new paths whose size matches a file this device deleted from
/// the bucket in the same round, or big enough to look up in the bucket
/// history. Only these are hashed for move detection.
fn remote_move_candidates(
    ctx: &Ctx,
    state: &SyncState,
    plan: &Plan,
) -> Vec<(String, u64)> {
    let sizes: HashSet<u64> = plan
        .remote_deletes
        .iter()
        .filter_map(|rel| state.files.tip(rel))
        .filter(|t| is_md5_etag(&t.etag) && t.size > 0)
        .map(|t| t.size)
        .collect();
    let failed = lock(&ctx.move_failed);
    plan.uploads
        .iter()
        .filter(|u| {
            (sizes.contains(&u.local.size) || u.local.size >= REUSE_MIN_BYTES)
                && state.files.cloud(&u.rel).is_none()
                && !failed.contains(&u.rel)
        })
        .map(|u| (u.rel.clone(), u.local.size))
        .collect()
}

/// Pair hashed new files with deleted bucket files of the same MD5: each
/// pair becomes one server-side move instead of an upload plus a delete.
/// Other big new files ask the server for a stored copy before upload.
fn pair_remote_moves(
    state: &SyncState,
    plan: &mut Plan,
    hashed: impl Iterator<Item = ((String, u64), Result<String, String>)>,
) {
    let mut gone: HashMap<(String, u64), Vec<String>> = HashMap::new();
    for rel in &plan.remote_deletes {
        if let Some(t) = state.files.tip(rel) {
            if is_md5_etag(&t.etag) {
                gone.entry((t.etag.to_ascii_lowercase(), t.size))
                    .or_default()
                    .push(rel.clone());
            }
        }
    }
    let mut pairs: HashMap<String, (Option<String>, String)> = HashMap::new();
    for ((rel, size), hash) in hashed {
        let Ok(md5) = hash else { continue };
        let key = (md5.to_ascii_lowercase(), size);
        match gone.get_mut(&key).and_then(Vec::pop) {
            Some(from) => {
                pairs.insert(rel, (Some(from), key.0));
            }
            None if size >= REUSE_MIN_BYTES => {
                pairs.insert(rel, (None, key.0));
            }
            None => {}
        }
    }
    if pairs.is_empty() {
        return;
    }
    let moved_from: HashSet<&String> = pairs
        .values()
        .filter_map(|(from, _)| from.as_ref())
        .collect();
    plan.remote_deletes.retain(|rel| !moved_from.contains(rel));
    let mut uploads = Vec::new();
    for u in std::mem::take(&mut plan.uploads) {
        match pairs.remove(&u.rel) {
            Some((from, etag)) => plan.remote_moves.push(RemoteMove {
                from,
                etag,
                upload: u,
            }),
            None => uploads.push(u),
        }
    }
    plan.uploads = uploads;
}

/// Rename (or copy) one file on disk.
fn move_local(ctx: &Ctx, m: &LocalMove) -> Result<Synced, String> {
    let from = safe_join(&ctx.root, &m.from)?;
    let to = safe_join(&ctx.root, &m.download.rel)?;
    let unchanged = |path: &Path| Local::read(path) == Ok(m.from_local);
    if !unchanged(&from) {
        return Err("source changed".into());
    }
    if fs::symlink_metadata(&to).is_ok() {
        return Err("target exists".into());
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    if m.rename {
        fs::rename(&from, &to).map_err(|e| format!("rename: {e}"))?;
        return Ok(m.download.placed(&to));
    }
    // Copy through a temp file, then check the source did not change.
    let tmp = temp_path_for(&to);
    let copied = fs::copy(&from, &tmp).map_err(|e| format!("copy: {e}"));
    if copied.is_err() || !unchanged(&from) || fs::symlink_metadata(&to).is_ok() {
        let _ = fs::remove_file(&tmp);
        return Err(copied.err().unwrap_or_else(|| CHANGING.into()));
    }
    if let Err(err) = fs::rename(&tmp, &to) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("place: {err}"));
    }
    Ok(m.download.placed(&to))
}

/// The file changed on disk during the transfer. Not a failure: the next
/// round moves the new bytes.
const CHANGING: &str = "changed while syncing; will retry";

/// One file to move over the network.
trait Job: Sync {
    const DIR: Direction;
    const METHOD: Method;
    fn rel(&self) -> &str;
    /// Move the file. `url` signs it just before use.
    fn run(
        &self,
        ctx: &Ctx,
        reporter: &Reporter,
        url: &dyn Fn() -> Result<String, String>,
    ) -> Result<Synced, String>;
}

impl Job for Upload {
    const DIR: Direction = Direction::Up;
    const METHOD: Method = Method::Put;

    fn rel(&self) -> &str {
        &self.rel
    }

    fn run(
        &self,
        ctx: &Ctx,
        reporter: &Reporter,
        url: &dyn Fn() -> Result<String, String>,
    ) -> Result<Synced, String> {
        let url = url()?;
        reporter.file(Self::DIR, false, &self.rel);
        let store = ctx.store.for_file(&self.rel, self.local.size, true);
        let sent = with_retries(ctx, || store.put_file(&url, &self.abs));
        ctx.store.file_ended(&self.rel);
        let etag = sent?;
        // The bucket holds it now, also when the file here changed or went away
        // meanwhile: the next plan compares it with this and sends the change.
        Ok(self.local.synced(etag))
    }
}

impl Download {
    /// The state entry for the file now in place at `abs`.
    fn placed(&self, abs: &Path) -> Synced {
        Local {
            size: self.remote.size,
            mtime_ns: Local::read(abs).map_or(0, |l| l.mtime_ns),
        }
        .received(&self.remote)
    }
}

impl Job for Download {
    const DIR: Direction = Direction::Down;
    const METHOD: Method = Method::Get;

    fn rel(&self) -> &str {
        &self.rel
    }

    /// Download to a temp file next to the target, then rename it into place.
    fn run(
        &self,
        ctx: &Ctx,
        reporter: &Reporter,
        url: &dyn Fn() -> Result<String, String>,
    ) -> Result<Synced, String> {
        let abs = safe_join(&ctx.root, &self.rel)?;
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        // Temp file next to the target, so the final rename is atomic.
        let tmp = temp_path_for(&abs);
        let url = url()?;
        reporter.file(Self::DIR, false, &self.rel);
        // Only a plain MD5 ETag proves the bytes; multipart ETags do not.
        let md5 = if is_md5_etag(&self.remote.etag) {
            self.remote.etag.as_str()
        } else {
            ""
        };
        let size = self.remote.size;
        let store = ctx.store.for_file(&self.rel, size, false);
        let received = with_retries(ctx, || store.get_file_fast(&url, &tmp, size, md5));
        ctx.store.file_ended(&self.rel);
        received?;
        if self.keep_loser {
            // Upload the losing edit, then the winner again on top of it: the
            // bucket history then holds the edit this download replaces.
            let kept = [&abs, &tmp].into_iter().try_for_each(|path| {
                let urls = ctx
                    .api
                    .sign(Method::Put, std::slice::from_ref(&self.rel))
                    .map_err(|e| format!("sign: {e}"))?;
                with_retries(ctx, || ctx.store.put_file(&urls[0], path)).map(|_| ())
            });
            if let Err(err) = kept {
                let _ = fs::remove_file(&tmp);
                return Err(format!("keep the older edit: {err}"));
            }
        }
        // The user edited the file while it downloaded: keep their edit.
        if Local::read(&abs).ok() != self.local {
            let _ = fs::remove_file(&tmp);
            return Err(CHANGING.into());
        }
        if let Err(err) = fs::rename(&tmp, &abs) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("place: {err}"));
        }
        Ok(self.placed(&abs))
    }
}

/// A single-part ETag is the 32-hex MD5 of the bytes.
fn is_md5_etag(etag: &str) -> bool {
    etag.len() == 32 && etag.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Download temp file: same folder as the target, and a name the scanner and
/// watcher ignore.
fn temp_path_for(abs: &Path) -> PathBuf {
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    abs.with_file_name(format!(".{name}{TEMP_SUFFIX}"))
}

/// Nanoseconds since the UNIX epoch for `2026-01-02T03:04:05[.fff]Z`.
fn parse_rfc3339_ns(text: &str) -> Option<u64> {
    let text = text.trim().strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut t = clock.split(':').map(|p| p.parse::<i64>().ok());
    let (h, min, s) = (t.next()??, t.next()??, t.next()??);
    let mut nanos = 0i64;
    for (i, digit) in fraction.chars().take(9).enumerate() {
        nanos += i64::from(digit.to_digit(10)?) * 10i64.pow(8 - i as u32);
    }
    let days = logs::days_from_civil(y, m, day);
    let secs = days * 86_400 + h * 3600 + min * 60 + s;
    u64::try_from(secs * 1_000_000_000 + nanos).ok()
}

/// Retry a transfer in place: stores return 500/503 and drop connections
/// now and then, and one bad file should not fail a batch.
fn with_retries<T>(ctx: &Ctx, mut op: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            // Other bytes now: the same request will not help.
            Err(err) if attempt < TRANSFER_RETRIES && !ctx.stopping() && !bucket_moved_on(&err) => {
                attempt += 1;
                // Mostly a kept connection that the store closed: try at once.
                thread::sleep(Duration::from_millis(if attempt == 1 { 50 } else { 1000 }));
            }
            Err(err) => return Err(err),
        }
    }
}

/// A download found another version than the one asked for, or none: the file
/// was replaced or deleted since.
fn bucket_moved_on(err: &str) -> bool {
    err.contains("hash mismatch") || err.contains("size mismatch") || err.contains("missing in store")
}

/// Path under `root` with "/" separators, also for names that can't sync.
fn display_rel(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<_> = rel.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

/// Delete our temp files under `root`, left when the app was killed mid-download.
fn remove_stale_temps(root: &Path) {
    let mut removed = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() && !ft.is_symlink() {
                stack.push(path);
            } else if ft.is_file()
                && entry.file_name().to_string_lossy().ends_with(TEMP_SUFFIX)
                && fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        logs::append(&format!("sync: removed {removed} leftover temp file(s)"));
    }
}

fn normalize_rel_path(path: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(s) => {
                let s = s.to_string_lossy();
                if s == ".." || s.contains('\\') {
                    return Err("this name can't sync".into());
                }
                parts.push(s.to_string());
            }
            std::path::Component::CurDir => {}
            _ => return Err(format!("invalid path: {}", path.display())),
        }
    }
    if parts.is_empty() {
        return Err("empty relative path".into());
    }
    Ok(parts.join("/"))
}

fn remove_local_file(root: &Path, rel: &str) -> Result<(), String> {
    if rel.trim().is_empty() {
        return Ok(());
    }
    let abs = safe_join(root, rel)?;
    match fs::remove_file(&abs) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("remove {}: {err}", abs.display())),
    }
}

fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.replace('\\', "/");
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|p| p == "..") {
        return Err(format!("unsafe relative path: {rel}"));
    }
    let mut abs = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        abs.push(part);
    }
    Ok(abs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file under `root` that syncs, and every folder.
    fn walked(root: &Path) -> (BTreeMap<String, PathBuf>, BTreeSet<String>, index::Index) {
        let mut table = table::Table::default();
        let index = index::Index::read(root, &mut table).unwrap();
        let files = table.unsettled(false).into_iter().map(|rel| (rel.clone(), root.join(rel))).collect();
        (files, index.folders.clone(), index)
    }

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("bst-{tag}-{nanos}"));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn tip(etag: &str) -> Synced {
        Synced {
            etag: etag.into(),
            size: 5,
            mtime_ns: 100,
            sent: None,
        }
    }

    fn local(mtime_ns: u64) -> Option<Local> {
        Some(Local { size: 5, mtime_ns })
    }

    fn remote(etag: &str) -> RemoteFile {
        RemoteFile {
            path: "a.txt".into(),
            size: 5,
            etag: etag.into(),
            modified: "2026-01-02T03:04:05.000Z".into(),
            sent: None,
        }
    }

    #[test]
    fn decide_compares_three_ways() {
        let t = tip("e1");
        let same = remote("e1");
        let newer = remote("e2");
        // Nothing changed.
        assert_eq!(
            decide(Some(&t), local(100), Some(&same), false),
            Decision::Skip
        );
        // Only the bucket changed.
        assert_eq!(
            decide(Some(&t), local(100), Some(&newer), false),
            Decision::Download
        );
        // Only the local file changed: upload unless the bytes are equal.
        assert_eq!(
            decide(Some(&t), local(200), Some(&same), false),
            Decision::Compare(Different::Upload)
        );
        // Both changed, or a file this device never synced: newer wins.
        assert_eq!(
            decide(Some(&t), local(200), Some(&newer), false),
            Decision::Compare(Different::NewerWins)
        );
        assert_eq!(
            decide(None, local(100), Some(&same), false),
            Decision::Compare(Different::NewerWins)
        );
        // New on one side only.
        assert_eq!(decide(None, local(100), None, false), Decision::Upload);
        assert_eq!(decide(None, None, Some(&same), false), Decision::Download);
        // Deleted locally: delete in the bucket only if nobody changed it.
        assert_eq!(
            decide(Some(&t), None, Some(&same), false),
            Decision::DeleteRemote
        );
        assert_eq!(
            decide(Some(&t), None, Some(&newer), false),
            Decision::Download
        );
        // Deleted in the bucket: delete locally only if the local file is untouched.
        assert_eq!(
            decide(Some(&t), local(100), None, false),
            Decision::DeleteLocal
        );
        assert_eq!(decide(Some(&t), local(200), None, false), Decision::Upload);
        // An empty listing after a full one never wipes the folder.
        assert_eq!(decide(Some(&t), local(100), None, true), Decision::Upload);
        assert_eq!(decide(Some(&t), None, None, false), Decision::Forget);
    }

    #[test]
    fn backup_folder_only_uploads() {
        let t = tip("aa");
        let same = local(100);
        let edited = local(2);
        let r_same = remote("aa");
        let r_new = remote("bb");
        fn backup(
            tip: Option<&Synced>,
            local: Option<Local>,
            remote: Option<&RemoteFile>,
        ) -> Decision {
            backup_only(decide(tip, local, remote, false), newly_sent(tip, remote))
        }
        // Deleted here: the bucket keeps it, noted as bucket-only.
        assert_eq!(backup(Some(&t), None, Some(&r_same)), Decision::Record);
        // In the bucket only: noted, never downloaded.
        assert_eq!(backup(None, None, Some(&r_new)), Decision::Record);
        assert_eq!(backup(Some(&t), same, Some(&r_new)), Decision::Record);
        // Gone from the bucket but still here: upload again.
        assert_eq!(backup(Some(&t), same, None), Decision::Upload);
        // Both changed: this computer's copy wins.
        assert_eq!(
            backup(Some(&t), edited, Some(&r_new)),
            Decision::Compare(Different::Upload)
        );
        assert_eq!(backup(None, same, None), Decision::Upload);

        // Uploaded on the site: comes down when it is not here, or is here
        // unchanged, also when this device noted it before it was marked.
        let sent = |etag, at: &str| RemoteFile {
            sent: Some(at.into()),
            ..remote(etag)
        };
        let noted = Synced { mtime_ns: 0, ..tip("bb") };
        let s_new = sent("bb", "T1");
        assert_eq!(backup(None, None, Some(&s_new)), Decision::Download);
        assert_eq!(backup(Some(&noted), None, Some(&s_new)), Decision::Download);
        assert_eq!(backup(Some(&t), same, Some(&s_new)), Decision::Download);
        assert_eq!(backup(Some(&tip("bb")), same, Some(&s_new)), Decision::Download);
        // This computer's own new or edited file still wins.
        assert_eq!(
            backup(Some(&t), edited, Some(&s_new)),
            Decision::Compare(Different::Upload)
        );
        assert_eq!(
            backup(None, same, Some(&s_new)),
            Decision::Compare(Different::Upload)
        );
        // Received once: it stays, and does not come back after a delete here.
        let got = Synced { sent: s_new.sent.clone(), ..tip("bb") };
        assert_eq!(backup(Some(&got), same, Some(&s_new)), Decision::Skip);
        assert_eq!(backup(Some(&got), None, Some(&s_new)), Decision::Record);
        let deleted = Synced { mtime_ns: 0, ..got };
        assert_eq!(backup(Some(&deleted), None, Some(&s_new)), Decision::Record);
        // The same file uploaded again on the site comes down again.
        assert_eq!(
            backup(Some(&deleted), None, Some(&sent("bb", "T2"))),
            Decision::Download
        );
    }

    #[test]
    fn backup_switched_to_sync_downloads_bucket_only_files() {
        let noted = Synced {
            mtime_ns: 0,
            ..tip("aa")
        };
        let r = remote("aa");
        assert_eq!(decide(Some(&noted), None, Some(&r), false), Decision::Download);
        assert_eq!(
            backup_only(decide(Some(&noted), None, Some(&r), false), false),
            Decision::Record
        );
        // A file that was here and is gone was deleted here.
        assert_eq!(
            decide(Some(&tip("aa")), None, Some(&r), false),
            Decision::DeleteRemote
        );
    }

    #[test]
    fn folder_size_leaves_out_bucket_only_files() {
        let mut state = SyncState::default();
        let synced = |size, mtime_ns| Synced {
            etag: "e".into(),
            size,
            mtime_ns,
            sent: None,
        };
        state.files.set_tip("bucket-only.zip", Some(synced(500, 0)));
        assert_eq!(state.files.on_disk(), (0, 0));
        state.files.set_tip("here.zip", Some(synced(20, 1)));
        assert_eq!(state.files.on_disk(), (1, 20));
    }

    #[test]
    fn quiet_round_needs_a_listing_change() {
        let mut state = SyncState::default();
        let differs = |state: &SyncState| remote_differs(state, &BTreeMap::new());
        state.files.set_tip("a.txt", Some(tip("e1")));
        state.files.set_cloud("a.txt", Some(remote("e1")));
        assert!(!differs(&state));
        state.files.set_cloud("a.txt", Some(remote("e2")));
        assert!(differs(&state));
        let sent = RemoteFile { sent: Some("T1".into()), ..remote("e1") };
        state.files.set_cloud("a.txt", Some(sent.clone()));
        assert!(differs(&state));
        state.files.set_tip("a.txt", Some(Synced { sent: sent.sent, ..tip("e1") }));
        assert!(!differs(&state));
        state.files.set_cloud("a.txt", None);
        assert!(differs(&state));
    }

    #[test]
    fn parses_bucket_timestamps() {
        assert_eq!(parse_rfc3339_ns("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ns("2026-01-02T03:04:05.250Z"),
            Some(1_767_323_045_250_000_000)
        );
        assert_eq!(
            parse_rfc3339_ns("2024-03-01T00:00:00Z"),
            Some(1_709_251_200_000_000_000)
        );
        assert_eq!(parse_rfc3339_ns("nonsense"), None);
    }

    #[test]
    fn only_plain_md5_etags_are_checked() {
        assert!(is_md5_etag("d41d8cd98f00b204e9800998ecf8427e"));
        assert!(!is_md5_etag("d41d8cd98f00b204e9800998ecf8427e-3"));
        assert!(!is_md5_etag(""));
    }

    #[test]
    fn normalize_nested_relative_path() {
        let p = Path::new("a").join("b").join("c.txt");
        assert_eq!(normalize_rel_path(&p).unwrap(), "a/b/c.txt");
    }

    #[test]
    fn safe_join_rejects_dotdot() {
        assert!(safe_join(Path::new("/tmp/watch"), "../x").is_err());
    }

    #[test]
    fn scan_files_is_recursive() {
        let root = temp_root("scan");
        fs::create_dir_all(root.join("sub/nested")).unwrap();
        fs::write(root.join("top.txt"), b"a").unwrap();
        fs::write(root.join("sub/nested/deep.txt"), b"b").unwrap();
        let files = walked(&root).0;
        assert!(files.contains_key("top.txt"));
        assert!(files.contains_key("sub/nested/deep.txt"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn scan_ignores_download_temp_files() {
        let root = temp_root("scan-tmp");
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(temp_path_for(&root.join("a.txt")), b"partial").unwrap();
        let files = walked(&root).0;
        assert_eq!(files.keys().collect::<Vec<_>>(), vec!["a.txt"]);
        let _ = fs::remove_dir_all(root);
    }

    /// Not seen is not deleted: nothing under a folder that can't be read
    /// moves or is deleted, on either side. The rest of the folder syncs.
    #[test]
    fn an_unreadable_folder_is_left_alone() {
        let root = temp_root("unreadable");
        fs::write(root.join("new.txt"), b"new").unwrap();
        let stop = AtomicBool::new(false);
        let api = SyncApiClient::new("http://127.0.0.1:1", "unused");
        let ctx = Ctx::new(root.clone(), api, FileStore::new(), &stop);
        let unreadable = BTreeMap::from([("locked/deep".to_string(), "Access is denied.".to_string())]);
        let mut state = SyncState::default();
        for rel in ["locked/deep/a.txt", "locked/deep/b/c.txt", "locked/deeper.txt"] {
            state.files.set_tip(rel, Some(tip("e1")));
        }
        for rel in ["locked/deep/a.txt", "locked/deep/other.txt", "locked/deeper.txt"] {
            state.files.set_cloud(rel, Some(remote("e1")));
        }
        index::Index::read(&root, &mut state.files).unwrap();
        let (idle, all) = (HashSet::new(), Ignore::default());
        let plan =
            make_plan(&ctx, &mut state, &unreadable, &all, &idle, false, &mut Vec::new(), &mut HashSet::new());
        let uploads: Vec<_> = plan.uploads.iter().map(|u| u.rel.as_str()).collect();
        assert_eq!(uploads, ["new.txt"]);
        assert!(plan.downloads.is_empty() && plan.local_deletes.is_empty());
        // Outside the folder a missing file still counts as deleted.
        assert_eq!(plan.remote_deletes, ["locked/deeper.txt"]);
        assert_eq!(state.files.synced(), 3);

        // Changes under it do not start a scan at every poll.
        assert!(!remote_differs(&state, &unreadable));
        assert!(remote_differs(&state, &BTreeMap::new()));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn scan_goes_on_past_a_folder_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("noaccess");
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("in.txt"), b"in").unwrap();
        fs::write(root.join("ok.txt"), b"ok").unwrap();
        fs::write(root.join("a\\b.txt"), b"bad name").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let (files, _, index) = walked(&root);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["ok.txt"]);
        assert_eq!(index.unreadable.keys().collect::<Vec<_>>(), ["a\\b.txt", "locked"]);
        assert!(!index.unsure);
        assert!(index::Index::read(&root.join("missing"), &mut table::Table::default()).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quiet_polls_slow_down_for_backups_and_big_folders() {
        let secs = Duration::from_secs;
        assert_eq!(poll_wait(false, secs(0)), secs(4));
        assert_eq!(poll_wait(true, secs(0)), secs(60));
        assert_eq!(poll_wait(false, secs(3)), secs(9));
        assert_eq!(poll_wait(true, secs(40)), secs(120));
    }

    #[test]
    fn scan_ignores_junk_and_unfinished_files() {
        let root = temp_root("scan-junk");
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join(".DS_Store"), b"x").unwrap();
        fs::write(root.join("._a.txt"), b"x").unwrap();
        fs::write(root.join("~$report.docx"), b"x").unwrap();
        fs::write(root.join("DotNetZip-0k0b4th5.tmp"), b"x").unwrap();
        fs::write(root.join("~WRL0001.TMP"), b"x").unwrap();
        fs::write(root.join("film.mp4.crdownload"), b"x").unwrap();
        for dir in [".Trashes", ".tmp.driveupload", ".tmp.drivedownload"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("209710"), b"x").unwrap();
        }
        let files = walked(&root).0;
        assert_eq!(files.keys().collect::<Vec<_>>(), vec!["a.txt"]);
        assert!(is_ignored_path("docs/.DS_Store"));
        assert!(!is_ignored_path("docs/a.txt"));
        assert!(is_ignored_path(".tmp.driveupload/209710"));
        assert!(!is_ignored_path("docs/DotNetZip-notes.zip"));
        assert!(!is_ignored_path("docs/tmp/backup.part1.rar"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn temp_path_is_next_to_target() {
        let abs = Path::new("/w/docs/a.txt");
        let tmp = temp_path_for(abs);
        assert_eq!(tmp.parent(), abs.parent());
        assert!(is_ignored(&tmp.file_name().unwrap().to_string_lossy()));
    }

    #[test]
    fn hash_file_streams_and_matches_known_digest() {
        let root = temp_root("hash");
        let path = root.join("f.txt");
        fs::write(&path, b"abc").unwrap();
        let (md5, size) = hash_file(&path).unwrap();
        assert_eq!(md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(size, 3);
        let _ = fs::remove_dir_all(root);
    }

    fn offline_ctx<'a>(tag: &str, stop: &'a AtomicBool) -> Ctx<'a> {
        let root = temp_root(tag);
        fs::create_dir_all(&root).unwrap();
        Ctx::new(root, SyncApiClient::new("http://127.0.0.1:9", "t"), FileStore::new(), stop)
    }

    #[test]
    fn a_file_edited_during_a_delete_is_kept() {
        let stop = AtomicBool::new(false);
        let ctx = offline_ctx("edited-delete", &stop);
        let mut state = SyncState::default();
        for name in ["same.txt", "edited.txt"] {
            fs::write(ctx.root.join(name), b"first").unwrap();
            let tip = Local::read(&ctx.root.join(name)).unwrap().synced("e");
            state.files.set_tip(name, Some(tip));
        }
        fs::write(ctx.root.join("edited.txt"), b"a newer text").unwrap();
        let paths = ["same.txt".to_string(), "edited.txt".to_string()];
        let (removed, kept) = delete_local_all(&ctx, &mut state, &paths);
        assert!(!ctx.root.join("same.txt").exists());
        assert_eq!(fs::read(ctx.root.join("edited.txt")).unwrap(), b"a newer text");
        assert_eq!((removed, kept), (vec!["same.txt".to_string()], vec!["edited.txt".to_string()]));
        assert!(state.files.tip("edited.txt").is_some());
        let _ = fs::remove_dir_all(&ctx.root);
    }

    #[test]
    fn a_refused_rename_keeps_the_old_object_until_the_new_one_is_up() {
        let mut held = HashMap::from([("old.txt".to_string(), "new.txt".to_string())]);
        let deletes = || vec!["old.txt".to_string(), "other.txt".to_string()];
        let nobody = HashSet::new();
        let waits = Plan { uploads: vec![upload("new.txt", 5)], remote_deletes: deletes(), ..Plan::default() };
        let runs = Plan { remote_deletes: deletes(), ..Plan::default() };
        for (mut plan, busy) in [(waits, nobody.clone()), (runs, HashSet::from(["new.txt".to_string()]))] {
            hold_deletes(&mut plan, &busy, &mut held);
            assert_eq!(plan.remote_deletes, ["other.txt"]);
        }
        // Uploaded: nothing waits for it any more.
        let mut done = Plan { remote_deletes: deletes(), ..Plan::default() };
        hold_deletes(&mut done, &nobody, &mut held);
        assert_eq!(done.remote_deletes, deletes());
    }

    #[test]
    fn a_renamed_file_keeps_its_old_object_until_it_is_recognised() {
        let root = temp_root("rename-wait");
        fs::write(root.join("new.bin"), b"0123456789").unwrap();
        let stop = AtomicBool::new(false);
        let ctx = Ctx::new(root.clone(), SyncApiClient::new("http://127.0.0.1:9", "t"), FileStore::new(), &stop);
        let (md5, _) = hash_file(&root.join("new.bin")).unwrap();
        let mut state = SyncState::default();
        state.files.set_tip("old.bin", Some(synced(&md5, 10)));
        state.files.set_cloud("old.bin", Some(RemoteFile { size: 10, ..remote(&md5) }));
        index::Index::read(&root, &mut state.files).unwrap();
        let here = state.files.here("new.bin").unwrap();
        let (none, idle, all) = (BTreeMap::new(), HashSet::new(), Ignore::default());
        let mut plan =
            || make_plan(&ctx, &mut state, &none, &all, &idle, false, &mut Vec::new(), &mut HashSet::new());
        let first = plan();
        assert_eq!(first.to_hash, ["new.bin"]);
        assert!(first.remote_deletes.is_empty() && first.uploads.is_empty());
        lock(&ctx.hashes).insert("new.bin".into(), (here, md5.clone()));
        let second = plan();
        assert_eq!(second.remote_moves.len(), 1);
        assert!(second.to_hash.is_empty() && second.remote_deletes.is_empty() && second.uploads.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_nested_file() {
        let root = temp_root("remove");
        fs::create_dir_all(root.join("x/y")).unwrap();
        fs::write(root.join("x/y/z.txt"), b"hello").unwrap();
        remove_local_file(&root, "x/y/z.txt").unwrap();
        assert!(!root.join("x/y/z.txt").exists());
        // Removing a missing file is fine.
        remove_local_file(&root, "x/y/z.txt").unwrap();
        let _ = fs::remove_dir_all(root);
    }

    fn md5(n: u8) -> String {
        format!("{:032x}", n)
    }

    fn synced(etag: &str, size: u64) -> Synced {
        Synced {
            etag: etag.into(),
            size,
            mtime_ns: 1,
            sent: None,
        }
    }

    fn upload(rel: &str, size: u64) -> Upload {
        Upload {
            rel: rel.into(),
            abs: PathBuf::from(rel),
            local: Local { size, mtime_ns: 2 },
        }
    }

    fn download(rel: &str, etag: &str, size: u64) -> Download {
        Download {
            rel: rel.into(),
            remote: RemoteFile {
                path: rel.into(),
                size,
                etag: etag.into(),
                modified: "2026-01-02T03:04:05.000Z".into(),
                sent: None,
            },
            local: None,
            keep_loser: false,
        }
    }

    #[test]
    fn renamed_files_become_remote_moves() {
        let mut state = SyncState::default();
        state.files.set_tip("old/a.bin", Some(synced(&md5(1), 10)));
        state.files.set_tip("old/b.bin", Some(synced(&md5(2), 10)));
        let mut plan = Plan {
            uploads: vec![upload("new/a.bin", 10), upload("new/c.bin", 10)],
            remote_deletes: vec!["old/a.bin".into(), "old/b.bin".into()],
            ..Plan::default()
        };
        let hashed = vec![
            (("new/a.bin".to_string(), 10), Ok(md5(1).to_uppercase())),
            // Same size, other bytes: stays an upload.
            (("new/c.bin".to_string(), 10), Ok(md5(3))),
        ];
        pair_remote_moves(&state, &mut plan, hashed.into_iter());
        assert_eq!(plan.remote_moves.len(), 1);
        assert_eq!(plan.remote_moves[0].from.as_deref(), Some("old/a.bin"));
        assert_eq!(plan.remote_moves[0].upload.rel, "new/a.bin");
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].rel, "new/c.bin");
        assert_eq!(plan.remote_deletes, vec!["old/b.bin".to_string()]);
    }

    #[test]
    fn big_new_files_ask_the_bucket_history_first() {
        let state = SyncState::default();
        let big = REUSE_MIN_BYTES;
        let mut plan = Plan {
            uploads: vec![upload("new/big.bin", big), upload("new/small.bin", 10)],
            ..Plan::default()
        };
        let hashed = vec![
            (("new/big.bin".to_string(), big), Ok(md5(4))),
            (("new/small.bin".to_string(), 10), Ok(md5(5))),
        ];
        pair_remote_moves(&state, &mut plan, hashed.into_iter());
        assert_eq!(plan.remote_moves.len(), 1);
        assert_eq!(plan.remote_moves[0].from, None);
        assert_eq!(plan.remote_moves[0].etag, md5(4));
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].rel, "new/small.bin");
    }

    #[test]
    fn new_bucket_files_are_placed_from_local_bytes() {
        let held = Local {
            size: 10,
            mtime_ns: 1,
        };
        let mut sources: HashMap<String, Vec<(String, Local, bool)>> = HashMap::new();
        // a.bin left the bucket: rename. k.bin stays: copy.
        sources.insert(md5(1), vec![("old/a.bin".into(), held, true)]);
        sources.insert(md5(2), vec![("keep/k.bin".into(), held, false)]);
        let mut plan = Plan {
            downloads: vec![
                download("new/a.bin", &md5(1), 10),
                // A second new file with the same bytes: the rename source
                // is used once, so it downloads.
                download("new/a2.bin", &md5(1), 10),
                download("new/k.bin", &md5(2), 10),
                download("new/other.bin", &md5(3), 10),
            ],
            local_deletes: vec!["old/a.bin".into()],
            ..Plan::default()
        };
        pair_local_moves(&mut plan, sources);
        let moves: Vec<_> = plan
            .local_moves
            .iter()
            .map(|m| (m.from.as_str(), m.download.rel.as_str(), m.rename))
            .collect();
        assert_eq!(
            moves,
            vec![
                ("old/a.bin", "new/a.bin", true),
                ("keep/k.bin", "new/k.bin", false)
            ]
        );
        let downloads: Vec<_> = plan.downloads.iter().map(|d| d.rel.as_str()).collect();
        assert_eq!(downloads, vec!["new/a2.bin", "new/other.bin"]);
        assert!(plan.local_deletes.is_empty());
    }

    /// A backup folder against a live Laravel + S3 store (device C of
    /// `dev/e2e/two-device-sync.sh`): uploads only, and keeps what the
    /// computer deletes.
    #[test]
    #[ignore]
    fn backup_folder_e2e() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
        let (tx, rx) = std::sync::mpsc::channel::<AppCommand>();
        let mut reporter = Reporter::new(Outbox::new(tx));
        let stop = AtomicBool::new(false);
        let ctx = Ctx::new(
            temp_root("e2e-backup"),
            SyncApiClient::new(&env("BST_E2E_API"), &env("BST_E2E_C_TOKEN")),
            FileStore::new(),
            &stop,
        );
        let mut st = SyncState::default();
        let mut sync = |st: &mut SyncState| {
            let done = engine::run(&ctx, st, &mut reporter, true, &mut |_| {}).expect("sync");
            let said: Vec<_> = rx
                .try_iter()
                .filter(|m| matches!(m, AppCommand::Activity(_)))
                .collect();
            assert!(done, "sync wanted a retry: {said:?}");
        };
        let listed = |ctx: &Ctx| -> HashMap<String, String> {
            let listing = ctx.api.list_files().unwrap();
            assert!(listing.backup, "folder is not a backup folder");
            listing
                .files
                .into_iter()
                .map(|f| (f.path, f.etag))
                .collect()
        };

        // 1. Backups upload.
        fs::write(ctx.root.join("2026-12-01.zip"), b"backup one").unwrap();
        fs::write(ctx.root.join("2026-12-02.zip"), b"backup two").unwrap();
        sync(&mut st);
        assert_eq!(listed(&ctx).len(), 3);

        // The script uploaded this file on the site: it came down. Deleted
        // here, it stays in the bucket and does not come back.
        let from_site = ctx.root.join("docs/from-site.txt");
        assert_eq!(fs::read(&from_site).unwrap(), b"from the site");
        fs::remove_file(&from_site).unwrap();
        sync(&mut st);
        sync(&mut st);
        assert!(!from_site.exists(), "a deleted site upload came back");
        assert!(listed(&ctx).contains_key("docs/from-site.txt"));

        // 2. XD prunes an old backup: the bucket keeps it.
        fs::remove_file(ctx.root.join("2026-12-01.zip")).unwrap();
        sync(&mut st);
        sync(&mut st);
        assert!(
            listed(&ctx).contains_key("2026-12-01.zip"),
            "a local delete reached the bucket"
        );
        assert!(
            !ctx.root.join("2026-12-01.zip").exists(),
            "a pruned backup came back"
        );

        // 3. A file put into the bucket by someone else is not downloaded.
        let url = ctx
            .api
            .sign(Method::Put, &["from-elsewhere.txt".to_string()])
            .unwrap();
        let src = ctx
            .root
            .join("..")
            .join(format!("elsewhere-{}.txt", std::process::id()));
        fs::write(&src, b"elsewhere").unwrap();
        ctx.store.put_file(&url[0], &src).unwrap();
        sync(&mut st);
        assert!(
            !ctx.root.join("from-elsewhere.txt").exists(),
            "backup folder downloaded a file"
        );

        // 4. The server refuses to sign deletes in a backup folder.
        let url = ctx
            .api
            .sign(Method::Delete, &["2026-12-02.zip".to_string()]);
        assert!(url.is_err(), "server signed a delete in a backup folder");

        // 5. A quiet round changes nothing.
        let before = listed(&ctx);
        sync(&mut st);
        assert_eq!(before, listed(&ctx));

        let _ = fs::remove_file(&src);
        let _ = fs::remove_dir_all(&ctx.root);
    }

    /// Two-device run against a live Laravel + S3 store. Set up by
    /// `dev/e2e/two-device-sync.sh`; ignored in normal test runs.
    #[test]
    #[ignore]
    fn two_device_sync_e2e() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
        let (tx, rx) = std::sync::mpsc::channel::<AppCommand>();
        let mut reporter = Reporter::new(Outbox::new(tx));
        let stop = AtomicBool::new(false);
        let device = |tag: &str| {
            let root = temp_root(&format!("e2e-{tag}"));
            let ctx = Ctx::new(
                root,
                SyncApiClient::new(&env("BST_E2E_API"), &env(&format!("BST_E2E_{tag}_TOKEN"))),
                FileStore::new(),
                &stop,
            );
            (ctx, SyncState::default())
        };
        let (a, mut sa) = device("A");
        let (b, mut sb) = device("B");
        let mut sync = |ctx: &Ctx, st: &mut SyncState| {
            let done = engine::run(ctx, st, &mut reporter, true, &mut |_| {}).expect("sync");
            let said: Vec<_> = rx
                .try_iter()
                .filter(|m| matches!(m, AppCommand::Activity(_)))
                .collect();
            assert!(done, "sync wanted a retry: {said:?}");
        };
        let same_tree = |x: &Path, y: &Path| {
            let ((fx, dx, _), (fy, dy, _)) = (walked(x), walked(y));
            assert_eq!(dx, dy, "folders differ");
            let mut kx: Vec<_> = fx.keys().collect();
            let mut ky: Vec<_> = fy.keys().collect();
            kx.sort();
            ky.sort();
            assert_eq!(kx, ky);
            for (rel, px) in &fx {
                let hx = hash_file(px).unwrap().0;
                let hy = hash_file(&fy[rel]).unwrap().0;
                assert_eq!(hx, hy, "{rel} differs");
            }
        };
        let noisy = |len: usize, seed: u64| {
            let mut x = seed;
            (0..len)
                .map(|_| {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (x >> 33) as u8
                })
                .collect::<Vec<u8>>()
        };

        // 1. A seeds 260 files (more than one batch), a large file and an empty file.
        fs::create_dir_all(a.root.join("docs/deep")).unwrap();
        for i in 0..260 {
            fs::write(
                a.root.join(format!("docs/n{i:03}.txt")),
                format!("note {i}"),
            )
            .unwrap();
        }
        fs::write(a.root.join("docs/deep/big.bin"), noisy(9 * 1024 * 1024, 7)).unwrap();
        fs::write(a.root.join("empty.txt"), b"").unwrap();
        let started = std::time::Instant::now();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        eprintln!("seed 262 files + 9 MiB: {:?}", started.elapsed());
        same_tree(&a.root, &b.root);
        assert_eq!(sa.files.synced(), 262);
        assert_eq!(sb.files.synced(), 262);

        // 2. B edits the big file, deletes one note, renames another.
        let mut big = fs::read(b.root.join("docs/deep/big.bin")).unwrap();
        big[5 * 1024 * 1024] ^= 0xFF;
        fs::write(b.root.join("docs/deep/big.bin"), &big).unwrap();
        fs::remove_file(b.root.join("docs/n000.txt")).unwrap();
        fs::rename(
            b.root.join("docs/n001.txt"),
            b.root.join("docs/renamed.txt"),
        )
        .unwrap();
        sync(&b, &mut sb);
        sync(&a, &mut sa);
        same_tree(&a.root, &b.root);
        assert!(!a.root.join("docs/n000.txt").exists());
        assert!(a.root.join("docs/renamed.txt").exists());

        // The state matches the disk and the bucket, so a quiet round does nothing.
        let listed = a.api.list_files().unwrap().files;
        for (tag, ctx, st) in [("A", &a, &sa), ("B", &b, &sb)] {
            assert_eq!(st.files.synced(), listed.len(), "{tag} state size");
            for (rel, abs) in walked(&ctx.root).0 {
                let remote = listed.iter().find(|f| f.path == rel).unwrap();
                let expected = Local::read(&abs).unwrap().synced(&*remote.etag);
                assert_eq!(st.files.tip(&rel), Some(expected), "{tag} {rel}");
            }
        }
        // No download temp file is left behind on either side.
        for ctx in [&a, &b] {
            let mut stack = vec![ctx.root.clone()];
            while let Some(dir) = stack.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    assert!(!path.to_string_lossy().ends_with(TEMP_SUFFIX), "{path:?}");
                    if path.is_dir() {
                        stack.push(path);
                    }
                }
            }
        }
        let before: Vec<_> = listed
            .iter()
            .map(|f| (f.path.clone(), f.etag.clone()))
            .collect();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        let after: Vec<_> = a
            .api
            .list_files()
            .unwrap()
            .files
            .iter()
            .map(|f| (f.path.clone(), f.etag.clone()))
            .collect();
        assert_eq!(before, after, "no-op round changed the bucket");

        // 3. Both edit the same file; the write that lands later (B's) wins on both sides.
        fs::write(a.root.join("empty.txt"), b"from A").unwrap();
        sync(&a, &mut sa);
        std::thread::sleep(Duration::from_millis(1500));
        fs::write(b.root.join("empty.txt"), b"from B").unwrap();
        sync(&b, &mut sb);
        sync(&a, &mut sa);
        same_tree(&a.root, &b.root);
        assert_eq!(fs::read(a.root.join("empty.txt")).unwrap(), b"from B");

        // A's older edit loses to B's newer one, but reaches the bucket first,
        // so its history keeps it. (rclone has no versions: count the bytes.)
        let (loser, winner) = (b"A edited this offline", b"B was later");
        fs::write(a.root.join("empty.txt"), loser).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        fs::write(b.root.join("empty.txt"), winner).unwrap();
        sync(&b, &mut sb);
        let sent = a.store.bytes_sent();
        sync(&a, &mut sa);
        assert_eq!(
            a.store.bytes_sent() - sent,
            (loser.len() + winner.len()) as u64,
            "the losing edit was not uploaded"
        );
        sync(&b, &mut sb);
        same_tree(&a.root, &b.root);
        assert_eq!(fs::read(b.root.join("empty.txt")).unwrap(), winner);

        // 4. A file put straight into the bucket lands on both devices.
        let url = a
            .api
            .sign(Method::Put, &["manual/by-hand.txt".to_string()])
            .unwrap();
        a.store
            .put_file(&url[0], &{
                let p = a
                    .root
                    .join("..")
                    .join(format!("hand-{}.txt", std::process::id()));
                fs::write(&p, b"by hand").unwrap();
                p
            })
            .unwrap();
        sync(&b, &mut sb);
        assert_eq!(
            fs::read(b.root.join("manual/by-hand.txt")).unwrap(),
            b"by hand"
        );

        // 5. Delete on A removes the file from the bucket and from B.
        fs::remove_file(a.root.join("docs/n002.txt")).unwrap();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        assert!(!b.root.join("docs/n002.txt").exists());

        // 6. A moves a folder: the bucket copies it inside the store and B
        // renames its own files. No file bytes go up or down.
        fs::create_dir_all(a.root.join("moved")).unwrap();
        fs::rename(a.root.join("docs/deep"), a.root.join("moved/deep")).unwrap();
        for i in 10..20 {
            fs::rename(
                a.root.join(format!("docs/n{i:03}.txt")),
                a.root.join(format!("moved/n{i:03}.txt")),
            )
            .unwrap();
        }
        let (sent, received) = (a.store.bytes_sent(), b.store.bytes_received());
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        same_tree(&a.root, &b.root);
        assert!(b.root.join("moved/deep/big.bin").exists());
        assert!(!b.root.join("docs/deep").exists(), "the moved folder stayed on B");
        assert_eq!(a.store.bytes_sent(), sent, "a move uploaded bytes");
        assert_eq!(
            b.store.bytes_received(),
            received,
            "a move downloaded bytes"
        );
        let listed: HashSet<String> = a
            .api
            .list_files()
            .unwrap()
            .files
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert!(listed.contains("moved/deep/big.bin") && !listed.contains("docs/deep/big.bin"));

        // A sorts files out of a folder tree and removes it, and deletes
        // another folder with its files: both folders go on B too.
        for i in 10..20 {
            let name = format!("n{i:03}.txt");
            fs::rename(a.root.join("moved").join(&name), a.root.join(&name)).unwrap();
        }
        fs::remove_dir_all(a.root.join("moved")).unwrap();
        fs::remove_dir_all(a.root.join("docs")).unwrap();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        same_tree(&a.root, &b.root);
        assert!(!b.root.join("moved").exists() && !b.root.join("docs").exists());

        // Folders without files: made, nested, renamed, emptied and deleted,
        // from both sides, and a quiet round leaves them alone.
        fs::create_dir_all(a.root.join("new/inner")).unwrap();
        fs::create_dir_all(a.root.join("plans")).unwrap();
        fs::write(a.root.join("plans/only.txt"), b"only").unwrap();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        same_tree(&a.root, &b.root);
        assert!(b.root.join("new/inner").is_dir());
        fs::rename(b.root.join("new"), b.root.join("renamed")).unwrap();
        fs::remove_file(b.root.join("plans/only.txt")).unwrap();
        sync(&b, &mut sb);
        sync(&a, &mut sa);
        same_tree(&a.root, &b.root);
        assert!(a.root.join("renamed/inner").is_dir() && !a.root.join("new").exists());
        assert!(a.root.join("plans").is_dir(), "a folder emptied on B left A");
        for (ctx, st) in [(&a, &mut sa), (&b, &mut sb)] {
            let saved = st.folders.clone();
            sync(ctx, st);
            assert_eq!(st.folders, saved);
        }
        fs::remove_dir(a.root.join("renamed/inner")).unwrap();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        same_tree(&a.root, &b.root);
        assert!(b.root.join("renamed").is_dir() && !b.root.join("renamed/inner").exists());
        fs::remove_dir_all(b.root.join("renamed")).unwrap();
        fs::remove_dir_all(b.root.join("plans")).unwrap();
        sync(&b, &mut sb);
        sync(&a, &mut sa);
        same_tree(&a.root, &b.root);
        assert!(!a.root.join("renamed").exists() && !a.root.join("plans").exists());

        // Both engines live at the same time, as on two computers.
        let halt = AtomicBool::new(false);
        let live = |tag: &str, root: &Path| {
            Ctx::new(
                root.to_path_buf(),
                SyncApiClient::new(&env("BST_E2E_API"), &env(&format!("BST_E2E_{tag}_TOKEN"))),
                FileStore::new(),
                &halt,
            )
        };
        let (la, lb) = (live("A", &a.root), live("B", &b.root));
        let (ra, rb) = (a.root.clone(), b.root.clone());
        let wait_for = |what: &str, secs: u64, ok: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !ok() {
                assert!(started.elapsed() < Duration::from_secs(secs), "{what}: not after {secs} s");
                thread::sleep(Duration::from_millis(50));
            }
            eprintln!("{what}: {:.1} s", started.elapsed().as_secs_f64());
        };
        let count = |root: &Path| fs::read_dir(root.join("backlog")).map_or(0, |all| all.count());
        fs::create_dir_all(ra.join("backlog")).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for i in 0..3000 {
            let path = ra.join(format!("backlog/{i:04}.txt"));
            fs::write(&path, format!("old {i}")).unwrap();
            fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        }
        struct Halt<'a>(&'a AtomicBool);
        impl Drop for Halt<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        thread::scope(|scope| {
            // Also when an assert fails: let the engines end.
            let _halt = Halt(&halt);
            for (ctx, st) in [(&la, &mut sa), (&lb, &mut sb)] {
                scope.spawn(move || {
                    let mut reporter = Reporter::new(Outbox::new(std::sync::mpsc::channel().0));
                    engine::run(ctx, st, &mut reporter, false, &mut |_| {}).expect("engine");
                });
            }
            // Small changes pass the backlog.
            wait_for("backlog started", 60, &|| count(&rb) > 50);
            fs::write(ra.join("urgent.txt"), b"now").unwrap();
            fs::remove_file(ra.join("empty.txt")).unwrap();
            fs::create_dir_all(ra.join("urgent folder/in")).unwrap();
            wait_for("urgent file, delete and folder", 20, &|| {
                fs::read(rb.join("urgent.txt")).is_ok_and(|b| b == b"now")
                    && !rb.join("empty.txt").exists()
                    && rb.join("urgent folder/in").is_dir()
            });
            eprintln!("B had {} of 3000 then", count(&rb));
            fs::rename(rb.join("urgent folder"), rb.join("urgent renamed")).unwrap();
            wait_for("folder renamed on B", 20, &|| {
                ra.join("urgent renamed/in").is_dir() && !ra.join("urgent folder").exists()
            });
            wait_for("whole backlog", 120, &|| count(&rb) == 3000);

            // A small change is there at once, also while nothing else happens.
            thread::sleep(Duration::from_secs(3));
            let mut times = Vec::new();
            let mut arrives = |what: &str, ok: &dyn Fn() -> bool| {
                let started = Instant::now();
                while !ok() {
                    assert!(started.elapsed() < Duration::from_secs(10), "{what}: not after 10 s");
                    thread::sleep(Duration::from_millis(5));
                }
                times.push(started.elapsed());
                thread::sleep(Duration::from_millis(700));
            };
            for i in 0..5 {
                let (name, text) = (format!("quick{i}.txt"), format!("quick {i}"));
                for (from, to) in [(&ra, &rb), (&rb, &ra)] {
                    let there = |path: PathBuf, text: &str| fs::read_to_string(path).is_ok_and(|t| t == text);
                    fs::write(from.join(&name), &text).unwrap();
                    arrives("new file", &|| there(to.join(&name), &text));
                    fs::write(from.join(&name), "edited").unwrap();
                    arrives("edit", &|| there(to.join(&name), "edited"));
                    fs::rename(from.join(&name), from.join("quick renamed.txt")).unwrap();
                    arrives("rename", &|| there(to.join("quick renamed.txt"), "edited") && !to.join(&name).exists());
                    fs::remove_file(from.join("quick renamed.txt")).unwrap();
                    arrives("delete", &|| !to.join("quick renamed.txt").exists());
                }
            }
            for (what, skip) in ["new file", "edit", "rename", "delete"].iter().zip(0..) {
                let mut all: Vec<_> = times.iter().skip(skip).step_by(4).map(|t| t.as_millis()).collect();
                all.sort();
                eprintln!("{what} arrives after (ms): {all:?}");
            }

            // Both people work at once, each mostly in their own files.
            let seed = std::env::var("BST_E2E_SEED").ok().and_then(|n| n.parse().ok());
            let mut x: u64 = seed.unwrap_or(42);
            let mut roll = |n: u64| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (x >> 33) % n
            };
            for step in 0..400 {
                let root = if roll(2) == 0 { &ra } else { &rb };
                let side = if root == &ra { "a" } else { "b" };
                let owner = if roll(10) == 0 { "shared" } else { side };
                let dir = root.join(format!("work/{owner}{}", roll(4)));
                let file = dir.join(format!("{}.txt", roll(6)));
                match roll(10) {
                    0..=4 => {
                        let _ = fs::create_dir_all(&dir);
                        let _ = fs::write(&file, format!("{step} {side}"));
                    }
                    5 => drop(fs::write(dir.join("large.bin"), noisy(300_000, roll(5)))),
                    6 => drop(fs::remove_file(&file)),
                    7 => drop(fs::rename(&file, root.join(format!("work/{}-{}.txt", side, roll(9))))),
                    8 => drop(fs::rename(&dir, root.join(format!("work/{owner}{}", roll(4))))),
                    _ => drop(fs::remove_dir_all(&dir)),
                }
                thread::sleep(Duration::from_millis(roll(50)));
            }
            let tree = |root: &Path| {
                let (files, folders, _) = walked(root);
                let files: BTreeMap<_, _> =
                    files.iter().map(|(rel, abs)| (rel.clone(), hash_file(abs).ok())).collect();
                (files, folders)
            };
            // What only one side touched must end up exactly as it left it.
            let own = |root: &Path, side: &str| {
                let (files, folders) = tree(root);
                let mine = |rel: &String| rel.starts_with(&format!("work/{side}"));
                (
                    files.into_iter().filter(|(rel, _)| mine(rel)).collect::<Vec<_>>(),
                    folders.into_iter().filter(mine).collect::<Vec<_>>(),
                )
            };
            let (left_a, left_b) = (own(&ra, "a"), own(&rb, "b"));
            wait_for("both sides the same after 400 random changes", 90, &|| tree(&ra) == tree(&rb));
            assert_eq!(own(&ra, "a"), left_a, "work done on A was lost or came back");
            assert_eq!(own(&rb, "b"), left_b, "work done on B was lost or came back");
            // And they stay so.
            let (before, files) = (tree(&ra), tree(&ra).0.len());
            thread::sleep(Duration::from_secs(10));
            assert_eq!(tree(&ra), before, "A changed after everything was synced");
            assert_eq!(tree(&rb), before, "B changed after everything was synced");
            assert_eq!(la.api.list_files().unwrap().files.len(), files, "the bucket differs");
        });
        same_tree(&a.root, &b.root);

        // 7. Google Drive moves pieces of files through a folder in here, and
        // a browser is still downloading. None of it reaches the bucket or B.
        // A piece that an older version sent is left alone on both sides.
        let drive = a.root.join(".tmp.driveupload");
        fs::create_dir_all(&drive).unwrap();
        fs::write(drive.join("209684"), b"sent by an older version").unwrap();
        let old = ".tmp.driveupload/209684".to_string();
        let url = a.api.sign(Method::Put, std::slice::from_ref(&old)).unwrap();
        let etag = with_retries(&a, || a.store.put_file(&url[0], &drive.join("209684"))).unwrap();
        let known = Local::read(&drive.join("209684")).unwrap().synced(etag);
        sa.files.set_tip(&old, Some(known));
        fs::write(drive.join("209710"), noisy(1024 * 1024, 9)).unwrap();
        fs::write(a.root.join("film.mp4.crdownload"), b"half").unwrap();
        fs::write(a.root.join("copied.mp4"), b"half").unwrap();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        let junk: Vec<_> = (a.api.list_files().unwrap().files.into_iter())
            .map(|f| f.path)
            .filter(|p| p.contains(".tmp.driveupload") || p.contains("crdownload"))
            .collect();
        assert_eq!(junk, [old], "unfinished files reached the bucket");
        assert!(!b.root.join(".tmp.driveupload").exists(), "pieces reached B");
        assert!(drive.join("209684").exists() && drive.join("209710").exists());

        // Both files are complete now: the whole files replace the halves.
        fs::write(a.root.join("copied.mp4"), b"half and the rest").unwrap();
        fs::write(a.root.join("film.mp4.crdownload"), b"the whole film").unwrap();
        fs::rename(a.root.join("film.mp4.crdownload"), a.root.join("film.mp4")).unwrap();
        sync(&a, &mut sa);
        sync(&b, &mut sb);
        assert_eq!(fs::read(b.root.join("copied.mp4")).unwrap(), b"half and the rest");
        assert_eq!(fs::read(b.root.join("film.mp4")).unwrap(), b"the whole film");

        let _ = fs::remove_dir_all(&a.root);
        let _ = fs::remove_dir_all(&b.root);
    }

    #[test]
    fn missing_watch_folder_fails_round() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut reporter = Reporter::new(Outbox::new(tx));
        let stop = AtomicBool::new(false);
        let missing = std::env::temp_dir().join(format!(
            "bst-missing-watch-folder-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&missing);
        let ctx = Ctx::new(
            missing,
            SyncApiClient::new("http://127.0.0.1:1", "unused"),
            FileStore::new(),
            &stop,
        );
        let mut st = SyncState::default();
        let err = engine::run(&ctx, &mut st, &mut reporter, true, &mut |_| {})
            .err()
            .expect("missing watch folder must return Err");
        assert!(err.to_string().contains("watch folder not found"), "got {err}");
    }
}

#[cfg(test)]
mod revoke_tests {
    use super::store::tests::serve_once;
    use crate::config::{self, Config};
    use std::fs;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    /// These tests all write the one (test) config file.
    static CONFIG_FILE: Mutex<()> = Mutex::new(());

    fn paired(pair_api_base: &str) -> (Config, MutexGuard<'static, ()>) {
        let guard = CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = Config {
            pair_api_base: pair_api_base.into(),
            device_uuid: "old-device".into(),
            customer: "old-folder".into(),
            ..Config::default()
        };
        (config::save_pairing_candidate(cfg, "old-token").unwrap(), guard)
    }

    #[test]
    fn disconnect_tells_the_server() {
        let (url, requests) = serve_once("200 OK", "", b"{}".to_vec());
        let (mut cfg, _guard) = paired(&url);
        config::clear_pairing(&mut cfg).unwrap();
        assert!(!config::is_paired(&cfg));
        let (head, _) = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("POST /obj/api/sync/disconnect "), "{head}");
        assert!(head.contains("Authorization: Bearer old-token\r\n"), "{head}");
    }

    #[test]
    fn disconnect_works_when_the_server_has_no_endpoint() {
        let (url, requests) = serve_once("404 Not Found", "", Vec::new());
        let (mut cfg, _guard) = paired(&url);
        config::clear_pairing(&mut cfg).unwrap();
        assert!(!config::is_paired(&cfg));
        assert!(!config::is_paired(&config::load()));
        requests.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn disconnect_does_not_wait_for_a_silent_server() {
        // Accepts the connection and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut cfg, _guard) = paired(&format!("http://{}", listener.local_addr().unwrap()));
        let started = Instant::now();
        config::clear_pairing(&mut cfg).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!config::is_paired(&config::load()));
    }

    /// Stop runs on the window's thread: it must not wait for the server, and
    /// the next engine must wait for the stopped one.
    #[test]
    fn stop_does_not_wait_and_engines_never_overlap() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let accept = |wait: Duration| {
            let until = Instant::now() + wait;
            loop {
                match listener.accept() {
                    Ok((stream, _)) => return Some(stream),
                    Err(_) if Instant::now() > until => return None,
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        };
        let (mut cfg, _guard) = paired(&format!("http://{}", listener.local_addr().unwrap()));
        let root = std::env::temp_dir().join(format!("bst-stop-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        cfg.watch_folder = root.display().to_string();

        let (tx, status) = std::sync::mpsc::channel();
        let first = super::SyncEngine::start(cfg.clone(), tx).unwrap();
        // The first engine now waits for an answer that does not come.
        let silent = accept(Duration::from_secs(10)).expect("first engine lists the bucket");
        let started = Instant::now();
        first.stop();
        assert!(started.elapsed() < Duration::from_secs(1), "stop waited");
        while status.try_recv().is_ok() {}
        assert_eq!(
            status.try_recv().err(),
            Some(std::sync::mpsc::TryRecvError::Disconnected),
            "a stopped engine can still send status"
        );

        let (tx, _status) = std::sync::mpsc::channel();
        let second = super::SyncEngine::start(cfg.clone(), tx).unwrap();
        assert!(accept(Duration::from_secs(1)).is_none(), "two engines ran at once");
        drop(silent);
        assert!(accept(Duration::from_secs(10)).is_some(), "second engine did not start");
        second.stop();
        crate::secret::remove_device_token(&cfg.device_token_enc);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disconnect_works_offline() {
        let (mut cfg, _guard) = paired("http://127.0.0.1:1");
        config::clear_pairing(&mut cfg).unwrap();
        assert!(!config::is_paired(&config::load()));
    }

    #[test]
    fn a_new_pairing_revokes_the_old_token_only() {
        let (url, requests) = serve_once("200 OK", "", b"{}".to_vec());
        let (mut cfg, _guard) = paired(&url);
        cfg.device_uuid = "new-device".into();
        cfg.customer = "new-folder".into();
        let cfg = config::save_pairing_candidate(cfg, "new-token").unwrap();
        let (head, _) = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.contains("Authorization: Bearer old-token\r\n"), "{head}");
        assert_eq!(crate::secret::decrypt(&cfg.device_token_enc).unwrap(), "new-token");
        assert_eq!(config::load().customer, "new-folder");
        crate::secret::remove_device_token(&cfg.device_token_enc);
    }

    #[test]
    fn a_pairing_that_cannot_be_saved_keeps_the_old_one() {
        let (url, requests) = serve_once("200 OK", "", b"{}".to_vec());
        let (cfg, _guard) = paired(&url);
        // A folder in place of the config file makes the save fail.
        let path = crate::paths::app_support_dir().join("backupsynctool.json");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let result = config::save_pairing_candidate(cfg.clone(), "new-token");
        fs::remove_dir(&path).unwrap();
        assert!(result.is_err());
        assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
        assert_eq!(crate::secret::decrypt(&cfg.device_token_enc).unwrap(), "old-token");
        crate::secret::remove_device_token(&cfg.device_token_enc);
    }
}

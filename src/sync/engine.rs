//! The coordinator. It owns the state and never waits for a transfer: workers
//! take work from the `Queue`, and every result comes back as an event. A
//! small change is planned and sent at once, whatever else is moving.

use super::client::{ApiError, Change as Remote, Changes, Listing, Method, MoveRequest, RemoteFile};
use super::folders::{folders_differ, make_folders, plan_folders, remove_emptied_folders, remove_folders};
use super::index::Index;
use super::queue::{Lane, Queue, Task, Work, HUGE_BYTES};
use super::state::{SyncState, Synced};
use super::watch::{Change, FolderWatcher};
use super::*;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};

pub(super) enum Event {
    Listing { asked: Instant, result: Result<Listing, ApiError> },
    Changes(Result<Changes, ApiError>),
    /// The server wrote down what this device changed.
    Told { paths: Vec<String>, result: Result<HashMap<String, u64>, ApiError> },
    Done { task: Task, result: Result<Got, Fail> },
    Disk(Change),
}

pub(super) enum Got {
    Synced(Synced),
    Hash(String),
    Done,
}

#[derive(Debug)]
pub(super) enum Fail {
    /// The server does not answer.
    Api(ApiError),
    /// The server has no copy to use: send the file itself.
    Refused,
    /// The file changed on disk meanwhile.
    Changing,
    /// The file was replaced or deleted in the bucket meanwhile.
    MovedOn,
    Stopped,
    Other(String),
}

/// How often the coordinator looks at its clocks, at least.
const STEP: Duration = Duration::from_millis(250);
const SHORT_STEP: Duration = Duration::from_millis(10);
/// A changed path is read when it was quiet this long, or after the longest wait.
const QUIET: Duration = Duration::from_millis(80);
/// The same when a path is gone: many programs save by putting a new file in
/// place of the old one, and a rename is two events.
const QUIET_GONE: Duration = Duration::from_millis(300);
const QUIET_MAX: Duration = Duration::from_secs(5);
/// Least time between two plans.
const PLAN_GAP: Duration = Duration::from_millis(50);
/// The whole folder is walked this often, in case an event was lost.
const RESCAN: Duration = Duration::from_secs(600);
const SAVE_GAP: Duration = Duration::from_secs(5);
const URL_LIFE: Duration = Duration::from_secs(50 * 60);
const LIST_RETRY: Duration = Duration::from_secs(60);
const MAX_HOLD: Duration = Duration::from_secs(300);
/// Least time between two reports of what this device changed.
const TELL_GAP: Duration = Duration::from_millis(250);
/// Files found equal on both sides after a crash are reported, unless there
/// are more: then this is a new pairing.
const MAX_FOUND: usize = 200;

/// Signed URLs, asked for in batches just before use.
#[derive(Default)]
struct Signer {
    put: Mutex<HashMap<String, (String, Instant)>>,
    get: Mutex<HashMap<String, (String, Instant)>>,
    /// The server did not answer: do not let every worker find out by itself.
    down: AtomicBool,
}

impl Signer {
    fn url(&self, ctx: &Ctx, queue: &Queue, method: Method, rel: &String) -> Result<String, ApiError> {
        let mut urls = lock(if method == Method::Put { &self.put } else { &self.get });
        if let Some((url, at)) = urls.remove(rel) {
            if at.elapsed() < URL_LIFE {
                return Ok(url);
            }
        }
        if self.down.load(Ordering::Acquire) {
            return Err(ApiError::Other("offline".into()));
        }
        let mut paths = queue.upcoming(BATCH_FILES - 1, |task| match (&task.work, method) {
            (Work::Up(u), Method::Put) => Some(&u.rel),
            (Work::Down(d), Method::Get) => Some(&d.rel),
            _ => None,
        });
        paths.retain(|path| path != rel && !urls.contains_key(path));
        paths.push(rel.clone());
        let signed = match ctx.api.sign(method, &paths) {
            Err(ApiError::Other(err)) if paths.len() > 1 && !ctx.stopping() => {
                // One bad path must not stop the others.
                logs::append(&format!("sync: sign {} files: {err}", paths.len()));
                paths = vec![rel.clone()];
                ctx.api.sign(method, &paths)
            }
            other => other,
        };
        let signed = signed.inspect_err(|err| {
            if !err.is_refusal() {
                self.down.store(true, Ordering::Release);
            }
        })?;
        if urls.len() > 5000 {
            urls.clear();
        }
        let now = Instant::now();
        let mut own = String::new();
        for (path, url) in paths.into_iter().zip(signed) {
            if path == *rel {
                own = url;
            } else {
                urls.insert(path, (url, now));
            }
        }
        Ok(own)
    }
}

/// What moved since the last time everything was synced: the window shows it
/// as one sync.
#[derive(Default)]
struct Session {
    started: Option<Instant>,
    files: u64,
    up: u64,
    down: u64,
    cloud: u64,
}

struct Engine<'a> {
    ctx: &'a Ctx<'a>,
    state: &'a mut SyncState,
    reporter: &'a mut Reporter,
    queue: &'a Queue,
    signer: &'a Signer,
    index: Option<Index>,
    /// Folders with an entry in the bucket. `None`: the server does not tell.
    entries: Option<BTreeSet<String>>,
    listed: bool,
    backup: bool,
    offline: bool,
    /// What is newer than the last listing, by path. A listing asked for
    /// earlier does not know about it. Folders end in "/".
    fresh: HashMap<String, Fresh>,
    /// The change to ask after. `None`: no listing yet, or a server without a
    /// list of changes.
    cursor: Option<u64>,
    /// The listing already holds every change up to this one.
    base: u64,
    /// The number of what this device did last, by path. An earlier change
    /// that arrives late is old.
    told: HashMap<String, u64>,
    asking: bool,
    ask_at: Instant,
    missed: u32,
    /// Something changed here or elsewhere at this time.
    active: Instant,
    /// The folder's size may have changed since it was last shown.
    resized: bool,
    old_apps: bool,
    telling: bool,
    tell_at: Instant,
    /// Changed again while it was being told.
    again: HashSet<String>,
    /// The plan each untold path comes from. The newest is told first.
    tell_rank: HashMap<String, u64>,
    /// Paths with file-system events: first and last time, and whether a
    /// folder there must be read in full.
    touched: HashMap<PathBuf, (Instant, Instant, bool)>,
    /// Failed paths: how often, and when to try again.
    holds: HashMap<String, (u32, Instant)>,
    /// The plan that first had the path. Later ones go first.
    seen: HashMap<String, u64>,
    plan_no: u64,
    plan_at: Option<Instant>,
    planned: Instant,
    rescan_at: Instant,
    list_at: Instant,
    listing: bool,
    asked: Option<Instant>,
    last_change: Instant,
    unplanned: bool,
    session: Session,
    sent: VecDeque<(Instant, u64)>,
    received: VecDeque<(Instant, u64)>,
    status_at: Instant,
    unsaved: bool,
    saved: Instant,
    checked: u64,
}

struct Fresh {
    at: Instant,
    number: Option<u64>,
    /// `None`: gone.
    file: Option<RemoteFile>,
}

/// Run until the engine stops, or with `until_idle` until both sides are the
/// same. False: some files failed and wait for another try.
pub(super) fn run(
    ctx: &Ctx,
    state: &mut SyncState,
    reporter: &mut Reporter,
    until_idle: bool,
    save: &mut dyn FnMut(&SyncState),
) -> Result<bool, ApiError> {
    let queue = Queue::default();
    let signer = Signer::default();
    let lines = reporter.for_workers();
    let (tx, rx) = channel::<Event>();
    let (ask, asks) = channel::<()>();
    let result = thread::scope(|scope| {
        for (lane, max, workers) in [
            (Lane::Edit, u64::MAX, 1),
            (Lane::Rename, u64::MAX, 1),
            (Lane::Lookup, u64::MAX, 2),
            (Lane::Big, u64::MAX, BIG_WORKERS),
            (Lane::Big, HUGE_BYTES, 1),
            (Lane::Hash, u64::MAX, HASH_WORKERS - 1),
            (Lane::Hash, HUGE_BYTES, 1),
        ] {
            for _ in 0..workers {
                let (tx, queue, signer, lines) = (tx.clone(), &queue, &signer, &lines);
                scope.spawn(move || {
                    while let Some(batch) = queue.take(lane, max) {
                        for (task, result) in work(ctx, queue, signer, lines, batch) {
                            let _ = tx.send(Event::Done { task, result });
                        }
                    }
                });
            }
        }
        let (small, queue_ref, signer_ref, lines_ref) = (tx.clone(), &queue, &signer, &lines);
        scope.spawn(move || small_worker(scope, ctx, queue_ref, signer_ref, lines_ref, small));
        let (ask_changes, questions) = channel::<u64>();
        let answers = tx.clone();
        scope.spawn(move || {
            for since in questions {
                let _ = answers.send(Event::Changes(ctx.api.changes(since)));
            }
        });
        let (tell, reports) = channel::<Vec<String>>();
        let answers = tx.clone();
        scope.spawn(move || {
            for paths in reports {
                let result = ctx.api.changed(&paths);
                let _ = answers.send(Event::Told { paths, result });
            }
        });
        let (warm, colds) = channel::<()>();
        scope.spawn(move || {
            for () in colds {
                ctx.store.warm_up();
            }
        });
        let listings = tx.clone();
        scope.spawn(move || {
            for () in asks {
                let asked = Instant::now();
                let result = ctx.api.list_files();
                let _ = listings.send(Event::Listing { asked, result });
            }
        });
        let now = Instant::now();
        let mut engine = Engine {
            ctx,
            state,
            reporter,
            queue: &queue,
            signer: &signer,
            index: None,
            entries: None,
            listed: false,
            backup: false,
            offline: false,
            fresh: HashMap::new(),
            cursor: None,
            base: 0,
            told: HashMap::new(),
            asking: false,
            ask_at: now,
            missed: 0,
            active: now,
            resized: true,
            old_apps: false,
            telling: false,
            tell_at: now,
            again: HashSet::new(),
            tell_rank: HashMap::new(),
            touched: HashMap::new(),
            holds: HashMap::new(),
            seen: HashMap::new(),
            plan_no: 0,
            plan_at: None,
            planned: now,
            rescan_at: now,
            list_at: now,
            listing: false,
            asked: None,
            last_change: now,
            unplanned: false,
            session: Session::default(),
            sent: VecDeque::new(),
            received: VecDeque::new(),
            status_at: now,
            unsaved: false,
            saved: now,
            checked: 0,
        };
        let asks = Asks { listing: &ask, changes: &ask_changes, tell: &tell, warm: &warm };
        let result = engine.run(rx, &tx, &asks, until_idle, save);
        drop((ask, ask_changes, tell, warm));
        queue.close();
        result
    });
    result
}

/// Small files go many at a time, but most of the day there are none: each
/// worker starts the next one while files wait, and the extra ones end.
fn small_worker<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    ctx: &'scope Ctx<'scope>,
    queue: &'scope Queue,
    signer: &'scope Signer,
    lines: &'scope Reporter,
    tx: Sender<Event>,
) {
    while let Some(batch) = queue.take(Lane::Small, u64::MAX) {
        if queue.wants_helper() {
            let tx = tx.clone();
            scope.spawn(move || small_worker(scope, ctx, queue, signer, lines, tx));
        }
        for (task, result) in work(ctx, queue, signer, lines, batch) {
            let _ = tx.send(Event::Done { task, result });
        }
    }
}

/// The threads that talk to the server for the coordinator.
struct Asks<'a> {
    listing: &'a Sender<()>,
    changes: &'a Sender<u64>,
    tell: &'a Sender<Vec<String>>,
    warm: &'a Sender<()>,
}

impl Engine<'_> {
    fn run(
        &mut self,
        rx: Receiver<Event>,
        tx: &Sender<Event>,
        asks: &Asks,
        until_idle: bool,
        save: &mut dyn FnMut(&SyncState),
    ) -> Result<bool, ApiError> {
        let mut watcher = None;
        let result = loop {
            if self.ctx.stopping() {
                break Ok(true);
            }
            let first = match rx.recv_timeout(self.step(Instant::now())) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break Ok(true),
            };
            let mut failed = None;
            let was_active = self.active;
            for event in first.into_iter().chain(rx.try_iter()) {
                if let Err(err) = self.event(event, until_idle) {
                    failed = Some(err);
                    break;
                }
            }
            if let Some(err) = failed {
                break Err(err);
            }

            let now = Instant::now();
            if self.active != was_active && self.listed && !self.offline && self.ctx.store.is_cold() {
                let _ = asks.warm.send(());
            }
            self.read_touched(now);
            if now >= self.rescan_at {
                if watcher.is_none() && !until_idle {
                    // First, so no change between the walk and the watch is lost.
                    watcher = FolderWatcher::start(&self.ctx.root, tx.clone());
                }
                if let Err(err) = self.walk() {
                    if until_idle {
                        break Err(ApiError::Other(err));
                    }
                    // The folder is gone: watch the new one when it is back.
                    watcher = None;
                    self.missing(&err);
                }
            }
            if self.index.is_some() && !self.listing && now >= self.list_at {
                self.listing = true;
                self.asked = Some(now);
                let _ = asks.listing.send(());
            }
            self.talk(asks, now);
            if self.plan_at.is_some_and(|at| now >= at) && now >= self.planned + PLAN_GAP {
                self.plan_at = None;
                if self.listed && !self.offline && self.index.is_some() {
                    self.plan();
                }
            }
            if now >= self.status_at {
                self.status_at = now + PROGRESS_TICK;
                self.status();
            }
            if self.unsaved && now >= self.saved + SAVE_GAP {
                save(self.state);
                self.unsaved = false;
                // A long list takes time to write: less often then.
                self.saved = Instant::now() + now.elapsed() * 20;
            }
            if until_idle && self.settled(now) {
                break Ok(self.holds.is_empty());
            }
        };
        // Results that are already in.
        for event in rx.try_iter() {
            if let Event::Done { .. } = event {
                let _ = self.event(event, until_idle);
            }
        }
        save(self.state);
        self.reporter.badges.save(true);
        result
    }

    /// For tests: everything done, and both sides read again since.
    fn settled(&mut self, now: Instant) -> bool {
        if !self.listed || self.plan_at.is_some() || !self.queue.is_empty() || self.unplanned {
            return false;
        }
        if self.cursor.is_some() && !self.state.untold.is_empty() {
            return false;
        }
        if self.asked.is_some_and(|asked| asked > self.last_change) && !self.listing {
            self.status();
            return true;
        }
        if !self.listing {
            self.rescan_at = now;
            self.list_at = now;
        }
        false
    }

    /// How long to wait for an event: until something is due.
    fn step(&self, now: Instant) -> Duration {
        if !self.touched.is_empty() {
            return SHORT_STEP;
        }
        let ask_at = self.cursor.filter(|_| !self.asking).map(|_| self.ask_at);
        let tell_at = (self.cursor.is_some() && !self.telling && !self.offline && !self.state.untold.is_empty())
            .then_some(self.tell_at);
        let plan_at = self.plan_at.map(|at| at.max(self.planned + PLAN_GAP));
        (ask_at.into_iter().chain(plan_at).chain(tell_at))
            .map(|at| at.saturating_duration_since(now))
            .fold(STEP, Duration::min)
            .max(Duration::from_millis(1))
    }

    /// Ask what changed, and tell what this device changed.
    fn talk(&mut self, asks: &Asks, now: Instant) {
        let Some(cursor) = self.cursor.filter(|_| self.index.is_some()) else { return };
        if !self.asking && now >= self.ask_at {
            self.asking = true;
            let _ = asks.changes.send(cursor);
        }
        if !self.telling && !self.offline && now >= self.tell_at && !self.state.untold.is_empty() {
            self.telling = true;
            self.again.clear();
            let rank = |path: &String| std::cmp::Reverse(self.tell_rank.get(path).copied().unwrap_or(0));
            let mut paths: Vec<String> = self.state.untold.iter().cloned().collect();
            // Within one plan by name: a folder's entry before what was in it.
            paths.sort_by_key(rank);
            paths.truncate(BATCH_FILES);
            let _ = asks.tell.send(paths);
        }
    }

    fn plan_in(&mut self, wait: Duration) {
        let at = Instant::now() + wait;
        self.plan_at = Some(self.plan_at.map_or(at, |old| old.min(at)));
    }

    /// The watch folder can't be read. Nothing in it counts as deleted.
    fn missing(&mut self, err: &str) {
        if self.index.take().is_some() || !self.listed {
            logs::append(&format!("sync: {err}"));
        }
        self.queue.pause(true);
        self.offline = true;
        self.touched.clear();
        self.reporter.state(EngineState::MissingFolder);
        let now = Instant::now();
        self.rescan_at = now + ERROR_BACKOFF;
        self.list_at = now + ERROR_BACKOFF;
    }

    fn went_offline(&mut self, err: &ApiError) {
        if !self.offline {
            logs::append(&format!("sync: server not reached: {err}"));
        }
        self.offline = true;
        self.queue.pause(true);
        self.reporter.state(if fs::read_dir(&self.ctx.root).is_err() {
            EngineState::MissingFolder
        } else {
            EngineState::Offline
        });
        let retry = Instant::now() + ERROR_BACKOFF;
        if self.cursor.is_some() {
            self.ask_at = retry;
        } else {
            self.list_at = retry;
        }
    }

    /// The server answers again.
    fn online(&mut self) {
        self.missed = 0;
        if self.offline {
            self.offline = false;
            self.holds.clear();
            self.signer.down.store(false, Ordering::Release);
            self.queue.pause(false);
            self.tell_at = Instant::now();
            self.plan_in(Duration::ZERO);
        }
    }

    /// Walk the whole folder.
    fn walk(&mut self) -> Result<(), String> {
        if !self.ctx.root.is_dir() {
            return Err("watch folder not found".into());
        }
        if !self.listed && !self.reporter.shows_idle() {
            self.reporter.state(EngineState::Scanning);
        }
        let checked = badges::now_ms();
        let index = Index::read(&self.ctx.root, &mut self.state.files)?;
        let known = self.index.as_ref().map(|old| &old.unreadable);
        for (path, reason) in &index.unreadable {
            if !reason.is_empty() && !known.is_some_and(|known| known.contains_key(path)) {
                logs::append(&format!("sync: skip {path}: {reason}"));
                let (path, reason) = (path.clone(), reason.clone());
                self.reporter.line(Activity::Failed { path, reason });
            }
        }
        let now = Instant::now();
        self.rescan_at = now
            + if index.unsure {
                Duration::from_secs(2)
            } else if index.unreadable.is_empty() {
                RESCAN
            } else {
                UNREADABLE_RESCAN
            };
        self.index = Some(index);
        self.checked = checked;
        self.touched.clear();
        self.plan_in(Duration::ZERO);
        Ok(())
    }

    /// Read the paths whose events have settled.
    fn read_touched(&mut self, now: Instant) {
        if self.index.is_none() || self.touched.is_empty() {
            return;
        }
        if !self.touched.values().any(|(first, last, _)| now >= *last + QUIET || now >= *first + QUIET_MAX) {
            return;
        }
        let gone = self.touched.keys().any(|path| fs::symlink_metadata(path).is_err());
        let quiet = if gone { QUIET_GONE } else { QUIET };
        let ready: Vec<(PathBuf, bool)> = (self.touched.iter())
            .filter(|(_, (first, last, _))| now >= *last + quiet || now >= *first + QUIET_MAX)
            .map(|(path, (_, _, deep))| (path.clone(), *deep))
            .collect();
        if ready.is_empty() {
            return;
        }
        let checked = badges::now_ms();
        if !self.ctx.root.is_dir() {
            self.rescan_at = now;
            return;
        }
        let mut changed = false;
        if let Some(index) = &mut self.index {
            for (path, deep) in ready {
                self.touched.remove(&path);
                for rel in index.refresh(&mut self.state.files, &self.ctx.root, &path, deep) {
                    // A busy path is compared again when its work ends.
                    changed |= !self.queue.is_busy(&rel) && !matches_state(self.state, index, &rel);
                }
            }
            if index.unsure {
                self.rescan_at = self.rescan_at.min(now + Duration::from_secs(1));
            }
        }
        if changed {
            self.checked = checked;
            self.plan_in(Duration::ZERO);
        }
    }

    fn event(&mut self, event: Event, until_idle: bool) -> Result<(), ApiError> {
        match event {
            Event::Disk(Change::Lost) => self.rescan_at = Instant::now(),
            Event::Disk(Change::Paths(paths)) => {
                let now = Instant::now();
                if !paths.is_empty() {
                    self.at_work(now);
                }
                for (path, deep) in paths {
                    let seen = self.touched.entry(path).or_insert((now, now, deep));
                    seen.1 = now;
                    seen.2 |= deep;
                }
            }
            Event::Listing { asked, result } => {
                self.listing = false;
                match result {
                    Ok(listing) => self.listed(asked, listing),
                    Err(err) if until_idle || matches!(err, ApiError::Auth(_)) => return Err(err),
                    // Only the safety check: the list of changes goes on.
                    Err(err) if self.cursor.is_some() => {
                        logs::append(&format!("sync: listing failed: {err}"));
                        self.list_at = Instant::now() + LIST_RETRY;
                    }
                    Err(err) => self.went_offline(&err),
                }
            }
            Event::Changes(result) => {
                self.asking = false;
                match result {
                    Ok(changes) => self.changed(changes),
                    Err(err @ ApiError::Auth(_)) => return Err(err),
                    Err(err) => {
                        // One lost answer is not offline yet.
                        self.missed += 1;
                        self.ask_at = Instant::now() + Duration::from_secs(1);
                        if self.missed > 2 {
                            self.went_offline(&err);
                        }
                    }
                }
            }
            Event::Told { paths, result } => {
                self.telling = false;
                self.told(paths, result)?;
            }
            Event::Done { task, result } => {
                self.last_change = Instant::now();
                self.resized = true;
                let outcome = self.done(&task, result);
                self.queue.release(&task);
                outcome?;
            }
        }
        Ok(())
    }

    /// Something happens: ask for changes more often for a while.
    fn at_work(&mut self, now: Instant) {
        self.active = now;
        if !self.backup && !self.offline {
            self.ask_at = self.ask_at.min(now + CHANGES_POLL);
        }
    }

    /// Take over what changed in the bucket.
    fn changed(&mut self, answer: Changes) {
        let now = Instant::now();
        let wait = if self.backup {
            BACKUP_CHANGES_POLL
        } else if now < self.active + AT_WORK {
            CHANGES_POLL
        } else {
            QUIET_CHANGES_POLL
        };
        self.ask_at = now + wait;
        if self.cursor.is_none() || self.index.is_none() {
            return;
        }
        self.online();
        if answer.old_apps && !self.old_apps {
            logs::append("sync: a computer with an older app is at work: listing the whole folder more often");
            self.list_at = self.list_at.min(now + SYNC_POLL);
        }
        self.old_apps = answer.old_apps;
        if answer.reset {
            logs::append("sync: too much changed to tell one by one: listing the whole folder");
            self.cursor = None;
            self.list_at = now;
            return;
        }
        let mut news = false;
        for change in answer.changes {
            news |= self.apply(change, now);
        }
        // An answer from before the last listing does not turn the time back.
        let cursor = answer.cursor.max(self.base);
        if self.cursor.is_some_and(|old| cursor > old) {
            self.cursor = Some(cursor);
            // Maybe there is more.
            self.ask_at = now;
        }
        self.told.retain(|_, number| *number > cursor);
        if news {
            self.at_work(now);
            self.plan_in(Duration::ZERO);
        }
    }

    /// True when this device did not know it yet.
    fn apply(&mut self, change: Remote, now: Instant) -> bool {
        let Remote { number, path, file, url } = change;
        // Older than the listing, or than what this device did there itself.
        // What it still has to tell comes back with a number of its own.
        if number <= self.base
            || is_ignored_path(path.trim_end_matches('/'))
            || self.state.untold.contains(&path)
            || self.told.get(&path).is_some_and(|own| number < *own)
        {
            return false;
        }
        self.fresh.insert(path.clone(), Fresh { at: now, number: Some(number), file: file.clone() });
        if path.ends_with('/') {
            return self.set_folder(&path, file.is_some());
        }
        let known = |old: Option<&RemoteFile>| old.map(|f| (f.etag.clone(), f.sent.clone()));
        let before = known(self.state.files.cloud(&path).as_ref());
        if let (Some(url), Some(file)) = (url, &file) {
            if self.state.files.tip(&path).is_none_or(|tip| tip.etag != file.etag) {
                lock(&self.signer.get).insert(path.clone(), (url, now));
            }
        }
        let differs = before != known(file.as_ref());
        self.state.files.set_cloud(&path, file);
        differs
    }

    /// `path` ends in "/". True when that changed something.
    fn set_folder(&mut self, path: &str, there: bool) -> bool {
        let rel = path.trim_end_matches('/');
        // `None`: a backup folder, or a server that does not tell.
        let Some(entries) = &mut self.entries else { return false };
        if there { entries.insert(rel.to_string()) } else { entries.remove(rel) }
    }

    /// This device changed `path` in the bucket.
    fn did(&mut self, path: &str, file: Option<RemoteFile>) {
        self.fresh.insert(path.to_string(), Fresh { at: Instant::now(), number: None, file });
        // Nobody waits for what a backup folder uploads.
        if self.cursor.is_some() && !self.backup {
            self.state.untold.insert(path.to_string());
            self.again.insert(path.to_string());
            let plan = self.seen.get(path).copied().unwrap_or(self.plan_no);
            self.tell_rank.insert(path.to_string(), plan);
        }
    }

    fn told(&mut self, paths: Vec<String>, result: Result<HashMap<String, u64>, ApiError>) -> Result<(), ApiError> {
        let now = Instant::now();
        self.tell_at = now + TELL_GAP;
        let numbers = match result {
            Ok(numbers) => numbers,
            Err(err @ ApiError::Auth(_)) => return Err(err),
            Err(err) if err.is_refusal() => {
                logs::append(&format!("sync: the server refused a report of {} path(s): {err}", paths.len()));
                HashMap::new()
            }
            Err(err) => {
                logs::append(&format!("sync: report of {} path(s) failed: {err}", paths.len()));
                self.tell_at = now + ERROR_BACKOFF;
                return Ok(());
            }
        };
        self.unsaved = true;
        for path in paths {
            if self.again.contains(&path) {
                continue;
            }
            self.state.untold.remove(&path);
            self.tell_rank.remove(&path);
            if let Some(number) = numbers.get(&path) {
                if let Some(fresh) = self.fresh.get_mut(&path) {
                    fresh.number = Some(*number);
                }
                self.told.insert(path, *number);
            }
        }
        Ok(())
    }

    fn listed(&mut self, asked: Instant, listing: Listing) {
        let took = asked.elapsed();
        let ctx = self.ctx;
        if self.index.is_none() {
            return;
        }
        self.online();
        self.reporter.upload_only(listing.backup);
        if !self.listed || self.backup != listing.backup {
            logs::append(&format!(
                "sync: {}; listing {} files takes {:.1} s",
                if listing.backup {
                    "backup folder: only site uploads come down, deletes stay in the bucket"
                } else {
                    "sync folder: two-way"
                },
                listing.files.len(),
                took.as_secs_f64()
            ));
            self.plan_in(Duration::ZERO);
        }
        self.backup = listing.backup;
        self.listed = true;
        // A backup folder keeps its own folders; an older server has none.
        self.entries = listing.folders.filter(|_| !listing.backup).map(|all| {
            all.into_iter().filter(|f| !is_ignored_path(f)).collect()
        });
        let mut files = listing.files;
        files.retain(|f| !f.path.ends_with('/') && !is_ignored_path(&f.path));
        self.state.files.set_clouds(files);
        // What changed after the question wins over the answer.
        self.base = listing.cursor.unwrap_or(0);
        self.cursor = listing.cursor.map(|new| self.cursor.map_or(new, |old| old.max(new)));
        if self.cursor.is_none() {
            self.state.untold.clear();
        }
        let base = self.base;
        self.fresh.retain(|_, fresh| fresh.at >= asked && fresh.number.is_none_or(|number| number > base));
        let fresh: Vec<_> = self.fresh.iter().map(|(path, f)| (path.clone(), f.file.clone())).collect();
        for (path, file) in fresh {
            if path.ends_with('/') {
                self.set_folder(&path, file.is_some());
            } else {
                self.state.files.set_cloud(&path, file);
            }
        }
        let empty = BTreeMap::new();
        let unreadable = self.index.as_ref().map_or(&empty, |index| &index.unreadable);
        if remote_differs(self.state, unreadable)
            || self.entries.as_ref().is_some_and(|entries| {
                folders_differ(self.state, entries, unreadable, &lock(&ctx.stuck_folders))
            })
        {
            self.plan_in(Duration::ZERO);
        }
        self.list_at = Instant::now()
            + if self.cursor.is_some() && !self.old_apps {
                SAFETY_POLL
            } else {
                poll_wait(listing.backup, took)
            };
        give_back_memory();
    }

    /// Record one result.
    fn done(&mut self, task: &Task, result: Result<Got, Fail>) -> Result<(), ApiError> {
        let key = task.key();
        let got = match result {
            Ok(got) => got,
            Err(fail) => return self.failed(task, key, fail),
        };
        self.holds.remove(&key);
        if !matches!(task.work, Work::Hash { .. }) {
            self.unsaved = true;
            self.unplanned = true;
            self.session.files += 1;
        }
        match (&task.work, got) {
            (Work::Hash { rel, local, .. }, Got::Hash(md5)) => {
                lock(&self.ctx.hashes).insert(rel.clone(), (*local, md5));
                let mut more = false;
                self.queue.look(|task| more |= task.lane() == Lane::Hash);
                self.plan_in(if more { Duration::from_secs(1) } else { Duration::ZERO });
            }
            (Work::Up(u) | Work::Rename { upload: u, .. } | Work::Lookup { upload: u, .. }, Got::Synced(tip)) => {
                match &task.work {
                    Work::Up(_) => self.session.up += u.local.size,
                    _ => self.session.cloud += u.local.size,
                }
                let file = RemoteFile {
                    path: u.rel.clone(),
                    size: tip.size,
                    etag: tip.etag.clone(),
                    modified: String::new(),
                    sent: None,
                };
                self.did(&u.rel, Some(file.clone()));
                self.state.files.set_cloud(&u.rel, Some(file));
                self.state.files.set_tip(&u.rel, Some(tip));
                if let Work::Rename { from, .. } = &task.work {
                    self.gone_from_bucket(from);
                }
            }
            (Work::Down(d) | Work::Copy(LocalMove { download: d, .. }), Got::Synced(tip)) => {
                if matches!(task.work, Work::Down(_)) {
                    self.session.down += d.remote.size;
                }
                if d.keep_loser {
                    // Both versions went up again, for the bucket's history.
                    self.did(&d.rel, Some(d.remote.clone()));
                }
                if self.state.files.cloud(&d.rel).is_none_or(|now| now.etag != tip.etag) {
                    // Replaced or deleted elsewhere since.
                    self.plan_in(Duration::ZERO);
                }
                self.state.files.set_tip(&d.rel, Some(tip));
                self.reread(&d.rel);
            }
            (Work::Delete(rel), _) => self.gone_from_bucket(rel),
            (Work::PutFolder(rel), _) => {
                self.did(&key, Some(RemoteFile::folder(&key)));
                self.entries.get_or_insert_with(BTreeSet::new).insert(rel.clone());
                self.state.folders.insert(rel.clone());
            }
            (Work::DropFolder(rel), _) => {
                self.did(&key, None);
                if let Some(entries) = &mut self.entries {
                    entries.remove(rel);
                }
                self.state.folders.remove(rel);
            }
            _ => {}
        }
        // Changed here while it was on its way.
        if let Some(index) = &self.index {
            let same = |rel: &String| matches_state(self.state, index, rel);
            if !same(&key) || !task.other_key().is_none_or(same) {
                self.plan_in(Duration::ZERO);
            }
        }
        Ok(())
    }

    fn gone_from_bucket(&mut self, rel: &str) {
        self.state.files.set_tip(rel, None);
        self.state.files.set_cloud(rel, None);
        self.did(rel, None);
    }

    /// Read a path this device just wrote.
    fn reread(&mut self, rel: &str) {
        if let (Some(index), Ok(abs)) = (&mut self.index, safe_join(&self.ctx.root, rel)) {
            index.refresh(&mut self.state.files, &self.ctx.root, &abs, true);
        }
    }

    fn failed(&mut self, task: &Task, key: String, fail: Fail) -> Result<(), ApiError> {
        let tries = self.holds.get(&key).map_or(0, |(tries, _)| *tries) + 1;
        let refused = |engine: &mut Self| {
            if let Work::Rename { upload, .. } | Work::Lookup { upload, .. } = &task.work {
                lock(&engine.ctx.move_failed).insert(upload.rel.clone());
                if let Work::Rename { from, .. } = &task.work {
                    lock(&engine.ctx.held_deletes).insert(from.clone(), upload.rel.clone());
                }
            }
        };
        let wait = match fail {
            Fail::Stopped => return Ok(()),
            Fail::Api(ApiError::Auth(err)) => return Err(ApiError::Auth(err)),
            Fail::Refused => {
                refused(self);
                self.plan_in(Duration::ZERO);
                return Ok(());
            }
            Fail::Api(err) => {
                if tries > 2 {
                    refused(self);
                }
                self.went_offline(&err);
                ERROR_BACKOFF
            }
            Fail::Changing => {
                let dir = if matches!(task.work, Work::Down(_)) { Direction::Down } else { Direction::Up };
                if !matches!(task.work, Work::Delete(_)) {
                    self.reporter.line(Activity::Waiting { dir, path: key.clone() });
                }
                self.reread(&key);
                Duration::from_secs(2)
            }
            // The list of changes tells soon what is there now.
            Fail::MovedOn if self.cursor.is_some() && tries < 10 => Duration::from_millis(300),
            Fail::MovedOn => {
                self.list_at = Instant::now();
                ERROR_BACKOFF
            }
            Fail::Other(reason) => {
                logs::append(&format!("sync: {key}: {reason}"));
                if matches!(task.work, Work::Up(_) | Work::Down(_)) {
                    self.reporter.line(Activity::Failed { path: key.clone(), reason });
                }
                (ERROR_BACKOFF * 2u32.pow(tries.min(7) - 1)).min(MAX_HOLD)
            }
        };
        self.holds.insert(key, (tries, Instant::now() + wait));
        self.plan_in(wait);
        Ok(())
    }

    /// Compare both sides, do the quick local work, and queue the rest.
    fn plan(&mut self) {
        let ctx = self.ctx;
        if !ctx.root.is_dir() {
            self.rescan_at = Instant::now();
            return;
        }
        let Some(mut index) = self.index.take() else { return };
        let ignore = ignore::Ignore::load(&ctx.root);
        let mut skipped: HashSet<String> = index.unreadable.keys().cloned().collect();
        let before = (self.state.files.synced(), self.state.folders.clone());
        if !ignore.is_empty() {
            // Ignored paths drop out of the state too, so they are never deleted.
            self.state.files.forget(|rel| ignore.matched(rel).is_some());
            self.state.folders.retain(|rel| !ignore.matches(rel));
            if let Some(entries) = &mut self.entries {
                entries.retain(|rel| !ignore.matches(rel));
            }
        }
        let mut folders = index.folders.clone();
        folders.retain(|rel| !ignore.matches(rel));

        let (busy, reading) = (self.queue.busy(), self.queue.reading());
        let mut noted = Vec::new();
        let mut plan = make_plan(
            ctx, self.state, &index.unreadable, &ignore, &busy, self.backup, &mut noted, &mut skipped,
        );
        // A file being read may be one of these under a new name.
        plan.remote_deletes
            .retain(|rel| !self.state.files.tip(rel).is_some_and(|tip| reading.contains(&tip.size)));
        hold_deletes(&mut plan, &busy, &mut lock(&ctx.held_deletes));
        if self.plan_no == 0 && self.cursor.is_some() && !self.backup && noted.len() <= MAX_FOUND {
            // Equal on both sides, and new here: maybe the app ended right
            // after it sent them. Say it, or the others don't hear of it.
            self.state.untold.extend(noted.iter().cloned());
        }
        let folder_plan = self.entries.as_ref().map(|entries| {
            plan_folders(self.state, &folders, entries, &ignore, &plan, &index.unreadable, &busy)
        });
        let has_folder_plan = folder_plan.is_some();
        skipped.extend(lock(&ctx.oversize_logged).iter().cloned());

        // Quick work on this computer, at once.
        let mut left = Vec::new();
        let mut moved = Vec::new();
        let mut tasks = Vec::new();
        let (renames, copies): (Vec<_>, Vec<_>) = plan.local_moves.into_iter().partition(|m| m.rename);
        for m in renames {
            let to = m.download.rel.clone();
            match move_local(ctx, &m) {
                Ok(placed) => {
                    self.state.files.set_tip(&m.from, None);
                    self.state.files.set_tip(&to, Some(placed));
                    index.forget(&mut self.state.files, &m.from);
                    refresh(&mut index, self.state, ctx, &to);
                    self.reporter.badges.done(&to);
                    left.push(m.from);
                    moved.push(to);
                }
                Err(err) => {
                    logs::append(&format!("sync: local move {} -> {to} failed: {err}", m.from));
                    lock(&ctx.copy_failed).insert(to);
                    refresh(&mut index, self.state, ctx, &m.from);
                    self.plan_in(Duration::ZERO);
                }
            }
        }
        if !moved.is_empty() {
            logs::append(&format!("sync: placed {} file(s) from local copies", moved.len()));
        }
        self.reporter.finished(Direction::Moved, &moved);
        let (removed, kept) = delete_local_all(ctx, self.state, &plan.local_deletes);
        for rel in &removed {
            index.forget(&mut self.state.files, rel);
        }
        for rel in kept {
            refresh(&mut index, self.state, ctx, &rel);
            self.plan_in(Duration::from_secs(2));
        }
        self.reporter.finished(Direction::DeletedLocal, &removed);
        self.session.files += (moved.len() + removed.len()) as u64;
        left.extend(removed);
        if !has_folder_plan && !left.is_empty() {
            remove_emptied_folders(&ctx.root, &left);
            self.rescan_at = Instant::now() + Duration::from_secs(2);
        }
        if let Some(mut folders) = folder_plan {
            for rel in remove_folders(ctx, &mut folders) {
                index.forget(&mut self.state.files, &rel);
            }
            for rel in make_folders(ctx, &mut folders) {
                refresh(&mut index, self.state, ctx, &rel);
            }
            for rel in &folders.add_entry {
                folders.both.remove(rel);
            }
            // Until its entry is gone the folder counts as deleted here.
            folders.both.extend(folders.drop_entry.iter().cloned());
            self.state.folders = folders.both;
            tasks.extend(folders.add_entry.into_iter().map(Work::PutFolder));
            tasks.extend(folders.drop_entry.into_iter().map(Work::DropFolder));
        }

        tasks.extend(copies.into_iter().map(Work::Copy));
        tasks.extend(plan.remote_deletes.into_iter().map(Work::Delete));
        tasks.extend(plan.remote_moves.into_iter().map(|m| match m.from {
            Some(from) => Work::Rename { from, etag: m.etag, upload: m.upload },
            None => Work::Lookup { etag: m.etag, upload: m.upload },
        }));
        tasks.extend(plan.uploads.into_iter().map(Work::Up));
        tasks.extend(plan.downloads.into_iter().map(Work::Down));
        tasks.extend(plan.to_hash.into_iter().filter_map(|rel| {
            let (local, abs) = (self.state.files.here(&rel)?, safe_join(&ctx.root, &rel).ok()?);
            Some(Work::Hash { rel, abs, local })
        }));

        // What is new in this plan goes before what already waited.
        self.plan_no += 1;
        let now = Instant::now();
        let mut seen = HashMap::with_capacity(tasks.len());
        let mut pending = HashSet::with_capacity(tasks.len());
        let mut retry: Option<Instant> = None;
        let tasks: Vec<Task> = (tasks.into_iter())
            .filter_map(|work| {
                let mut task = Task { work, rank: (0, 0) };
                let key = task.key();
                let first = *self.seen.get(&key).unwrap_or(&self.plan_no);
                task.rank = (first, match &task.work {
                    Work::Down(d) => parse_rfc3339_ns(&d.remote.modified).unwrap_or(0),
                    Work::Up(u) | Work::Lookup { upload: u, .. } | Work::Rename { upload: u, .. } => u.local.mtime_ns,
                    Work::Hash { local, .. } => local.mtime_ns,
                    _ => 0,
                });
                seen.insert(key.clone(), first);
                pending.insert(key.clone());
                match self.holds.get(&key) {
                    Some((_, until)) if *until > now => {
                        retry = Some(retry.map_or(*until, |at| at.min(*until)));
                        None
                    }
                    _ => Some(task),
                }
            })
            .collect();
        for key in &busy {
            if let Some(first) = self.seen.get(key) {
                seen.insert(key.clone(), *first);
            }
            pending.insert(key.clone());
        }
        self.seen = seen;
        self.resized = true;
        self.holds.retain(|key, _| pending.contains(key));
        if let Some(at) = retry {
            self.plan_in(at - now);
        }
        if tasks.is_empty() && busy.is_empty() {
            lock(&ctx.hashes).clear();
        } else {
            self.session.started.get_or_insert(now);
        }
        self.reporter.badges.planned(self.state.root.clone(), self.checked, pending, skipped);
        self.queue.replace(tasks);
        self.unsaved |= !noted.is_empty() || !left.is_empty() || before != (self.state.files.synced(), self.state.folders.clone());
        self.index = Some(index);
        self.unplanned = false;
        // A plan over a long list takes time: leave room between two.
        self.planned = Instant::now() + now.elapsed() * 2;
        self.status_at = self.planned;
    }

    /// Tell the window what is left and how fast it goes.
    fn status(&mut self) {
        if self.offline || !self.listed || self.index.is_none() {
            return;
        }
        let progress = self.ctx.store.file_progress();
        let (mut files, mut up, mut down, mut cloud) = (0u64, 0u64, 0u64, 0u64);
        let (mut hash_files, mut hash_bytes) = (0u64, 0u64);
        let mut count = |work: &Work, bytes: u64| match work {
            Work::Hash { .. } => {
                hash_files += 1;
                hash_bytes += bytes;
            }
            work => {
                files += 1;
                match work {
                    Work::Up(_) => up += bytes,
                    Work::Down(_) => down += bytes,
                    Work::Rename { .. } | Work::Lookup { .. } => cloud += bytes,
                    _ => {}
                }
            }
        };
        self.queue.look(|task| count(&task.work, task.bytes()));
        // Files with a worker: only what is still to move.
        // What moved of them already counts as done, like the finished ones.
        let (mut up_done, mut down_done) = (self.session.up, self.session.down);
        for (sending, left, size) in self.ctx.store.moving() {
            let (to_move, done) =
                if sending { (&mut up, &mut up_done) } else { (&mut down, &mut down_done) };
            *to_move += left;
            *done += size - left;
        }
        files += self.queue.running_files();
        if files == 0 && hash_files == 0 && self.queue.is_empty() {
            if self.unplanned {
                // Settle folders and anything that changed on the way.
                self.plan_in(Duration::ZERO);
                return;
            }
            if self.plan_at.is_none() || !self.holds.is_empty() {
                self.session = Session::default();
                self.sent.clear();
                self.received.clear();
                if std::mem::take(&mut self.resized) {
                    self.reporter.folder_size(self.state);
                    give_back_memory();
                }
                self.reporter.state(EngineState::Idle);
                self.reporter.badges.save(true);
            }
            return;
        }
        let now = Instant::now();
        for (samples, total) in [
            (&mut self.sent, self.ctx.store.bytes_sent()),
            (&mut self.received, self.ctx.store.bytes_received()),
        ] {
            samples.push_back((now, total));
            while samples.len() > 2 && now.duration_since(samples[0].0) > RATE_WINDOW {
                samples.pop_front();
            }
        }
        self.reporter.tx.send(AppCommand::FileProgress(progress));
        self.reporter.folder_size(self.state);
        self.reporter.badges.save(false);
        if files == 0 {
            // Only reading files: show how far the check is.
            let (done_files, done_bytes) =
                lock(&self.ctx.hashes).values().fold((0, 0), |(n, b), (at, _)| (n + 1, b + at.size));
            return self.reporter.status(EngineStatus {
                state: EngineState::Scanning,
                transfer: Transfer {
                    check_files: done_files + hash_files,
                    check_bytes: done_bytes + hash_bytes,
                    checked_files: done_files,
                    checked_bytes: done_bytes,
                    ..Transfer::default()
                },
                ..Default::default()
            });
        }
        let session = &self.session;
        let elapsed = session.started.map_or(1.0, |at| at.elapsed().as_secs_f64().max(1.0));
        let (up_bps, down_bps) = (transfer_rate(&self.sent), transfer_rate(&self.received));
        let cloud_bps = if cloud > 0 { (session.cloud as f64 / elapsed) as u64 } else { 0 };
        let left = up + down + cloud;
        self.reporter.status(EngineStatus {
            state: EngineState::Syncing,
            need_files: files,
            need_bytes: left,
            transfer: Transfer {
                total_files: session.files + files,
                total_bytes: up_done + down_done + session.cloud + left,
                rate_bps: up_bps + down_bps + cloud_bps,
                up_total: up_done + up + cloud,
                down_total: down_done + down,
                up_left: up + cloud,
                down_left: down,
                cloud_left: cloud,
                cloud_bps,
                up_bps,
                down_bps,
                ..Transfer::default()
            },
        });
    }
}

fn refresh(index: &mut Index, state: &mut SyncState, ctx: &Ctx, rel: &str) {
    if let Ok(abs) = safe_join(&ctx.root, rel) {
        index.refresh(&mut state.files, &ctx.root, &abs, true);
    }
}

/// True when the path is here as it was last synced: nothing to do for it.
fn matches_state(state: &SyncState, index: &Index, key: &str) -> bool {
    if let Some(folder) = key.strip_suffix('/') {
        return state.folders.contains(folder) == index.folders.contains(folder);
    }
    if index.folders.contains(key) || state.folders.contains(key) {
        return state.folders.contains(key) == index.folders.contains(key) && state.files.tip(key).is_none();
    }
    match (state.files.tip(key), state.files.here(key)) {
        (Some(tip), Some(found)) => (tip.size, tip.mtime_ns) == (found.size, found.mtime_ns),
        // Mtime 0: a backup folder noted it, it is not here.
        (Some(tip), None) => tip.mtime_ns == 0,
        (None, None) => true,
        (None, Some(_)) => false,
    }
}

/// Do one batch. Every task gets a result.
fn work(
    ctx: &Ctx,
    queue: &Queue,
    signer: &Signer,
    lines: &Reporter,
    batch: Vec<Task>,
) -> Vec<(Task, Result<Got, Fail>)> {
    if ctx.stopping() {
        return batch.into_iter().map(|task| (task, Err(Fail::Stopped))).collect();
    }
    match &batch[0].work {
        Work::PutFolder(_) | Work::DropFolder(_) | Work::Delete(_) => return edit_bucket(ctx, lines, batch),
        Work::Rename { .. } | Work::Lookup { .. } => return copy_in_bucket(ctx, lines, batch),
        _ => {}
    }
    (batch.into_iter())
        .map(|task| {
            let result = match &task.work {
                Work::Up(u) => transfer(ctx, queue, signer, lines, u),
                Work::Down(d) => transfer(ctx, queue, signer, lines, d),
                Work::Copy(m) => match move_local(ctx, m) {
                    Ok(tip) => {
                        lines.badges.done(&m.download.rel);
                        lines.file(Direction::Moved, true, &m.download.rel);
                        Ok(Got::Synced(tip))
                    }
                    Err(err) => {
                        // The next plan downloads it.
                        lock(&ctx.copy_failed).insert(m.download.rel.clone());
                        logs::append(&format!("sync: local copy to {} failed: {err}", m.download.rel));
                        Err(Fail::Refused)
                    }
                },
                Work::Hash { abs, local, .. } => match hash_file(abs) {
                    Ok(_) if Local::read(abs) != Ok(*local) => Err(Fail::Changing),
                    Ok((md5, _)) => Ok(Got::Hash(md5)),
                    Err(err) => Err(Fail::Other(err)),
                },
                _ => Err(Fail::Stopped),
            };
            (task, result)
        })
        .collect()
}

fn transfer<J: Job>(ctx: &Ctx, queue: &Queue, signer: &Signer, lines: &Reporter, job: &J) -> Result<Got, Fail> {
    let api_error = std::cell::RefCell::new(None);
    let rel = job.rel().to_string();
    let result = job.run(ctx, lines, &|| {
        signer.url(ctx, queue, J::METHOD, &rel).map_err(|err| {
            let text = format!("sign: {err}");
            if !err.is_refusal() {
                *api_error.borrow_mut() = Some(err);
            }
            text
        })
    });
    match result {
        Ok(tip) => {
            lines.badges.done(&rel);
            lines.file(J::DIR, true, &rel);
            Ok(Got::Synced(tip))
        }
        Err(_) if ctx.stopping() => Err(Fail::Stopped),
        Err(err) if err == CHANGING => Err(Fail::Changing),
        Err(err) if J::METHOD == Method::Get && bucket_moved_on(&err) => Err(Fail::MovedOn),
        Err(err) => Err(api_error.take().map_or(Fail::Other(err), Fail::Api)),
    }
}

fn copy_in_bucket(ctx: &Ctx, lines: &Reporter, batch: Vec<Task>) -> Vec<(Task, Result<Got, Fail>)> {
    let moves: Vec<(Option<&String>, &String, &Upload)> = (batch.iter())
        .filter_map(|task| match &task.work {
            Work::Rename { from, etag, upload } => Some((Some(from), etag, upload)),
            Work::Lookup { etag, upload } => Some((None, etag, upload)),
            _ => None,
        })
        .collect();
    let requests: Vec<MoveRequest> = (moves.iter())
        .map(|(from, etag, upload)| MoveRequest {
            from: from.cloned(),
            to: upload.rel.clone(),
            etag: etag.to_string(),
        })
        .collect();
    let answer = ctx.api.move_files(&requests);
    let mut copied = 0usize;
    let results: Vec<Result<Got, Fail>> = match answer {
        Err(err) => {
            logs::append(&format!("sync: move call failed: {err}"));
            moves.iter().map(|_| Err(Fail::Api(err.clone()))).collect()
        }
        Ok(results) => (moves.iter().zip(results))
            .map(|((from, _, upload), result)| match result {
                Ok(etag) => {
                    copied += 1;
                    lines.badges.done(&upload.rel);
                    lines.file(Direction::Moved, true, &upload.rel);
                    Ok(Got::Synced(upload.local.synced(etag)))
                }
                Err(err) => {
                    // No stored copy is the normal case for a new file.
                    if from.is_some() || err != "Not found." {
                        let from = from.map_or("bucket history", |from| from.as_str());
                        logs::append(&format!("sync: move {from} -> {} failed: {err}", upload.rel));
                    }
                    Err(Fail::Refused)
                }
            })
            .collect(),
    };
    if copied > 0 {
        logs::append(&format!("sync: moved {copied} file(s) in the bucket"));
    }
    batch.into_iter().zip(results).collect()
}

/// Deletes and folder entries. All tasks of a batch are of one kind.
fn edit_bucket(ctx: &Ctx, lines: &Reporter, batch: Vec<Task>) -> Vec<(Task, Result<Got, Fail>)> {
    let put = matches!(batch[0].work, Work::PutFolder(_));
    let keys: Vec<String> = batch.iter().map(Task::key).collect();
    let urls = match ctx.api.sign(if put { Method::Put } else { Method::Delete }, &keys) {
        Ok(urls) => urls,
        Err(err) => {
            return (batch.into_iter())
                .map(|task| {
                    let fail = if err.is_refusal() { Fail::Other(err.to_string()) } else { Fail::Api(err.clone()) };
                    (task, Err(fail))
                })
                .collect();
        }
    };
    let jobs: Vec<(&String, &String)> = keys.iter().zip(&urls).collect();
    let results = pool::parallel_map(&jobs, TRANSFER_WORKERS, |(key, url)| {
        if ctx.stopping() {
            return Err(Fail::Stopped);
        }
        // The disk has the last word: what is here again is not deleted.
        if !put && (!ctx.root.is_dir() || is_here(&ctx.root, key.trim_end_matches('/'))) {
            return Err(Fail::Changing);
        }
        with_retries(ctx, || if put { ctx.store.put_folder(url) } else { ctx.store.delete(url) })
            .map(|()| Got::Done)
            .map_err(Fail::Other)
    });
    let deleted: Vec<String> = (batch.iter().zip(&results))
        .filter(|(task, result)| matches!(task.work, Work::Delete(_)) && result.is_ok())
        .map(|(task, _)| task.key())
        .collect();
    if !deleted.is_empty() {
        logs::append(&format!("sync: deleted {} file(s) from the bucket", deleted.len()));
        lines.finished(Direction::DeletedRemote, &deleted);
    } else {
        let what = if put { "made" } else { "removed" };
        let done = results.iter().filter(|r| r.is_ok()).count();
        logs::append(&format!("sync: {what} {done} folder(s) in the bucket"));
    }
    batch.into_iter().zip(results).collect()
}

/// True when the path exists under exactly this name. Windows and macOS also
/// find `A.txt` when only `a.txt` is there.
fn is_here(root: &Path, rel: &str) -> bool {
    let Ok(abs) = safe_join(root, rel) else { return false };
    if fs::symlink_metadata(&abs).is_err() {
        return false;
    }
    let mut dir = root.to_path_buf();
    rel.split('/').all(|name| {
        let found = fs::read_dir(&dir)
            .is_ok_and(|all| all.flatten().any(|entry| entry.file_name().to_string_lossy() == name));
        dir.push(name);
        found
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_here_only_under_its_exact_name() {
        let root = std::env::temp_dir().join(format!("bst-here-{}", std::process::id()));
        fs::create_dir_all(root.join("Docs")).unwrap();
        fs::write(root.join("Docs/a.txt"), b"a").unwrap();
        assert!(is_here(&root, "Docs/a.txt") && is_here(&root, "Docs"));
        for gone in ["Docs/A.txt", "docs/a.txt", "Docs/b.txt", "x"] {
            assert!(!is_here(&root, gone), "{gone}");
        }
        let _ = fs::remove_dir_all(root);
    }
}

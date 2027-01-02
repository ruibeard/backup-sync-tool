//! Shared application state for the native Windows and macOS shells.
//!
//! The in-process file sync engine owns transfer scheduling. Native controls
//! send `AppCommand`s and render immutable `AppSnapshot`s; they never model a
//! transport queue or attempt individual-file retries.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::{fmt, thread};

pub const MAX_RECENT_ACTIVITY: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    ReconnectRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkState {
    Idle,
    Scanning,
    Syncing,
    PausedForReconnect,
}

/// What the sync engine is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EngineState {
    #[default]
    Idle,
    Scanning,
    Syncing,
    /// The server does not answer.
    Offline,
    /// The watch folder is gone or can't be read.
    MissingFolder,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineStatus {
    pub state: EngineState,
    pub need_files: u64,
    pub need_bytes: u64,
    pub transfer: Transfer,
}

/// Size of the current sync round and its live speed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Transfer {
    pub total_files: u64,
    pub total_bytes: u64,
    /// Bytes per second, averaged over the last few seconds.
    pub rate_bps: u64,
    /// Upload and download bytes in this round.
    pub up_total: u64,
    pub down_total: u64,
    /// Upload and download bytes still to move.
    pub up_left: u64,
    pub down_left: u64,
    /// Bytes the server still has to copy inside the store: counted in
    /// `up_left` too, because a file without a stored copy uploads.
    pub cloud_left: u64,
    /// Speed of those copies, averaged over the round.
    pub cloud_bps: u64,
    /// Upload and download speed, bytes per second.
    pub up_bps: u64,
    pub down_bps: u64,
    /// Files present on both sides, hashed before the transfer starts.
    pub check_files: u64,
    pub check_bytes: u64,
    pub checked_files: u64,
    pub checked_bytes: u64,
}

/// One line of the activity list. `Display` writes the line kept in
/// `activity.log`, and `parse` reads it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// A file moving, or moved, in one direction.
    File {
        dir: Direction,
        done: bool,
        path: String,
    },
    /// The file changed during the transfer; the next round tries again.
    Waiting { dir: Direction, path: String },
    /// A file or folder that could not sync, and why.
    Failed { path: String, reason: String },
    Info(String),
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Activity::File { dir, done, path } => write!(f, "{} {path}", dir.verb(*done)),
            Activity::Waiting { dir, path } if *dir == Direction::Up => {
                write!(f, "Waiting to upload {path}")
            }
            Activity::Waiting { path, .. } => write!(f, "Waiting to download {path}"),
            Activity::Failed { path, reason } => write!(f, "Could not sync {path}: {reason}"),
            Activity::Info(message) => write!(f, "! {message}"),
        }
    }
}

impl Activity {
    pub fn parse(line: &str) -> Option<Self> {
        if let Some(message) = line.strip_prefix("! ") {
            return Some(Activity::Info(message.into()));
        }
        if let Some(path) = line.strip_prefix("Waiting to upload ") {
            return Some(Activity::Waiting { dir: Direction::Up, path: path.into() });
        }
        if let Some(path) = line.strip_prefix("Waiting to download ") {
            return Some(Activity::Waiting { dir: Direction::Down, path: path.into() });
        }
        if let Some(detail) = line.strip_prefix("Could not sync ") {
            let (path, reason) = detail.split_once(": ").unwrap_or((detail, ""));
            return Some(Activity::Failed { path: path.into(), reason: reason.into() });
        }
        let (verb, path) = line.split_once(' ')?;
        Direction::ALL
            .into_iter()
            .flat_map(|dir| [(dir, true), (dir, false)])
            .find(|(dir, done)| dir.verb(*done) == verb)
            .map(|(dir, done)| Activity::File { dir, done, path: path.into() })
    }

    /// The file this line is about, relative to the watch folder.
    pub fn path(&self) -> Option<&str> {
        match self {
            Activity::File { path, .. }
            | Activity::Waiting { path, .. }
            | Activity::Failed { path, .. } => Some(path),
            Activity::Info(_) => None,
        }
    }

    /// False while the file still moves or waits.
    pub fn is_finished(&self) -> bool {
        !matches!(self, Activity::File { done: false, .. } | Activity::Waiting { .. })
    }

    /// Row text, the same on Windows and macOS. A finished row is the file
    /// name only: the arrow already says the direction.
    pub fn label(&self) -> String {
        let name = file_name(self.path().unwrap_or_default());
        match self {
            Activity::File { dir: Direction::DeletedRemote | Direction::DeletedLocal, .. } => {
                format!("{name} deleted")
            }
            Activity::File { done: true, .. } => name.to_string(),
            Activity::File { dir, .. } => format!("{} {name}", dir.verb(false)),
            Activity::Waiting { .. } => format!("{name} changed, will retry"),
            Activity::Failed { reason, .. } if reason.is_empty() => format!("Could not sync {name}"),
            Activity::Failed { reason, .. } => format!("Could not sync {name}: {reason}"),
            Activity::Info(message) => message.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    /// Deleted here, so deleted on the server.
    DeletedRemote,
    /// Deleted on another device, so deleted here.
    DeletedLocal,
    /// Renamed or moved without moving the bytes again.
    Moved,
}

impl Direction {
    const ALL: [Direction; 5] = [
        Direction::Up,
        Direction::Down,
        Direction::DeletedRemote,
        Direction::DeletedLocal,
        Direction::Moved,
    ];

    /// Delete rows are faint: the file is gone.
    pub fn is_delete(self) -> bool {
        matches!(self, Direction::DeletedRemote | Direction::DeletedLocal)
    }

    /// Arrow for a file that moves, a cross for a delete.
    pub fn icon(self) -> &'static str {
        match self {
            Direction::Up => "\u{2191}",
            Direction::Down => "\u{2193}",
            Direction::DeletedRemote | Direction::DeletedLocal => "\u{00D7}",
            Direction::Moved => "\u{2192}",
        }
    }

    /// First word of the activity line. Deletes only show when done.
    pub fn verb(self, done: bool) -> &'static str {
        match (self, done) {
            (Direction::Up, false) => "Uploading",
            (Direction::Up, true) => "Uploaded",
            (Direction::Down, false) => "Downloading",
            (Direction::Down, true) => "Downloaded",
            (Direction::DeletedRemote, _) => "Deleted",
            (Direction::DeletedLocal, _) => "Removed",
            (Direction::Moved, false) => "Moving",
            (Direction::Moved, true) => "Moved",
        }
    }
}

/// Seconds since 1970, UTC.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// "14:05" for today, "Yesterday 23:10" for older times.
pub fn time_label(at: u64) -> String {
    let offset = local_offset_secs();
    let local = at as i64 + offset;
    let today = (unix_now() as i64 + offset).div_euclid(86_400);
    let day = local.div_euclid(86_400);
    let mins = local.rem_euclid(86_400) / 60;
    let clock = format!("{:02}:{:02}", mins / 60, mins % 60);
    if day == today {
        clock
    } else {
        format!("Yesterday {clock}")
    }
}

/// Local time minus UTC, in seconds.
#[cfg(windows)]
fn local_offset_secs() -> i64 {
    use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    let secs = |t: windows::Win32::Foundation::SYSTEMTIME| {
        crate::logs::days_from_civil(t.wYear as i64, t.wMonth as i64, t.wDay as i64) * 86_400
            + t.wHour as i64 * 3600
            + t.wMinute as i64 * 60
            + t.wSecond as i64
    };
    unsafe { secs(GetLocalTime()) - secs(GetSystemTime()) }
}

/// Local time minus UTC, in seconds.
#[cfg(target_os = "macos")]
fn local_offset_secs() -> i64 {
    objc2_foundation::NSTimeZone::localTimeZone().secondsFromGMT() as i64
}

#[cfg(not(any(windows, target_os = "macos")))]
fn local_offset_secs() -> i64 {
    0
}

/// Basename of a relative sync path (handles both `/` and `\`).
pub fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// "1,234 files · 2.3 GB" for the synced folder.
pub fn folder_summary(files: u64, bytes: u64) -> String {
    let digits = files.to_string();
    let mut count = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            count.push(',');
        }
        count.push(c);
    }
    let noun = if files == 1 { "file" } else { "files" };
    format!("{count} {noun} · {}", format_bytes(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSnapshot {
    pub connection: ConnectionState,
    /// A pairing request is running.
    pub pairing: bool,
    pub work: WorkState,
    pub watch_folder: Option<PathBuf>,
    pub folder_missing: bool,
    pub hub_connected: bool,
    pub local_files: u64,
    pub need_files: u64,
    pub need_bytes: u64,
    pub transfer: Transfer,
    /// Percent of each file moving now, by relative path.
    pub file_pct: HashMap<String, u8>,
    /// Activity lines, oldest first, each with the Unix time it arrived.
    pub activity: VecDeque<(u64, Activity)>,
    pub last_event_id: u64,
    /// `last_event_id` when sync last stopped: what moved then moves no more.
    pub stopped_at_event: u64,
    /// Incremented whenever activity is cleared (Disconnect, folder change, or Clear Activity).
    pub activity_epoch: u64,
    /// Unix time the folder was last seen fully in sync; 0 = not yet.
    pub synced_at: u64,
    /// Total size of the synced folder, from the engine's last round.
    pub folder_bytes: u64,
    /// A backup folder: only files uploaded on the site come down.
    pub upload_only: bool,
}

impl AppSnapshot {
    /// Activity lines from index `skip`, oldest first, without the files that
    /// were still moving when sync stopped.
    pub fn live_activity(&self, skip: usize) -> impl DoubleEndedIterator<Item = &(u64, Activity)> {
        let since_stop = self.last_event_id.saturating_sub(self.stopped_at_event) as usize;
        let first_running = self.activity.len().saturating_sub(since_stop);
        (self.activity.iter().enumerate().skip(skip))
            .filter(move |(i, (_, line))| *i >= first_running || line.is_finished())
            .map(|(_, line)| line)
    }

    /// The server line while connected; says when this is a backup folder.
    pub fn connected_label(&self) -> &'static str {
        if self.upload_only {
            "Connected · backup folder"
        } else {
            "Connected"
        }
    }

    /// Percent done in this sync round: by bytes, or by files when no bytes move.
    pub fn progress_pct(&self) -> u64 {
        let t = self.transfer;
        (t.total_bytes.saturating_sub(self.need_bytes) * 100)
            .checked_div(t.total_bytes)
            .or_else(|| {
                (t.total_files.saturating_sub(self.need_files) * 100).checked_div(t.total_files)
            })
            .unwrap_or(0)
    }

    /// "Upload 2.0 GB left · 5.1 MB/s   Download 10.3 GB left · 20.0 MB/s": bytes left
    /// and speed per direction. A direction with nothing to move is left out.
    /// Files the server copies by itself are "Copying in the cloud", not an upload.
    pub fn direction_detail(&self) -> String {
        let t = self.transfer;
        let mut parts = Vec::new();
        let up_left = t.up_left.saturating_sub(t.cloud_left);
        let up_total = if t.cloud_left > 0 { up_left } else { t.up_total };
        for (name, total, left, bps) in [
            ("Copying in the cloud:", t.cloud_left, t.cloud_left, t.cloud_bps),
            ("Upload", up_total, up_left, t.up_bps),
            ("Download", t.down_total, t.down_left, t.down_bps),
        ] {
            if total == 0 {
                continue;
            }
            let mut part = format!("{name} {} left", format_bytes(left));
            if bps > 0 {
                part.push_str(&format!(" · {}/s", format_bytes(bps)));
            }
            parts.push(part);
        }
        parts.join("   ")
    }

    /// "Comparing 120 of 3400 files · 4.1 GB of 20.0 GB" while hashing.
    pub fn checking_detail(&self) -> String {
        let t = self.transfer;
        if t.check_files == 0 {
            return String::new();
        }
        format!(
            "Comparing {} of {} files · {} of {}",
            t.checked_files,
            t.check_files,
            format_bytes(t.checked_bytes),
            format_bytes(t.check_bytes)
        )
    }

    /// Percent of the hashing done, by bytes.
    pub fn checking_pct(&self) -> u64 {
        let t = self.transfer;
        (t.checked_bytes * 100)
            .checked_div(t.check_bytes)
            .or_else(|| (t.checked_files * 100).checked_div(t.check_files))
            .unwrap_or(0)
    }

    /// Seconds left at the current speed.
    pub fn eta_secs(&self) -> Option<u64> {
        let rate = self.transfer.rate_bps;
        (rate > 0 && self.need_bytes > 0).then(|| self.need_bytes / rate)
    }
}

/// "512 B", "3.4 KB", "12.0 MB", "2.1 GB".
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// "45 s left", "12 min left", "2 h 5 min left".
pub fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} s left")
    } else if secs < 3600 {
        format!("{} min left", secs.div_ceil(60))
    } else {
        format!("{} h {} min left", secs / 3600, (secs % 3600) / 60)
    }
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            connection: ConnectionState::Disconnected,
            pairing: false,
            work: WorkState::Idle,
            watch_folder: None,
            folder_missing: false,
            hub_connected: false,
            local_files: 0,
            need_files: 0,
            need_bytes: 0,
            transfer: Transfer::default(),
            file_pct: HashMap::new(),
            activity: VecDeque::new(),
            last_event_id: 0,
            stopped_at_event: 0,
            activity_epoch: 0,
            synced_at: 0,
            folder_bytes: 0,
            upload_only: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum AppCommand {
    SetWatchFolder(PathBuf),
    PairingStarted,
    /// Pairing was cancelled or failed.
    PairingEnded,
    EngineStarting,
    /// User paused sync: stop work without faking a completed sync or connection.
    Paused,
    /// Clear the user-visible activity list (both in-memory and persisted `activity.log`).
    ClearActivity,
    /// Barrier: replies once all prior commands have been reduced and persisted.
    #[cfg_attr(windows, allow(dead_code))] // macOS shell synchronous refresh
    Flush(Sender<()>),
    EngineStatus(EngineStatus),
    Activity(Activity),
    /// Percent of each file moving now.
    FileProgress(HashMap<String, u8>),
    /// Files and bytes in the synced folder.
    FolderSize { files: u64, bytes: u64 },
    /// Whether the server says this is a backup folder.
    UploadOnly(bool),
    /// The pairing does not work any more, or the engine could not start.
    EngineFailed,
    Disconnected,
    #[cfg_attr(not(windows), allow(dead_code))] // Windows shell only
    Shutdown,
}

#[derive(Clone)]
pub struct AppHandle {
    pub commands: Sender<AppCommand>,
    snapshot: Arc<RwLock<Arc<AppSnapshot>>>,
}

impl AppHandle {
    pub fn send(&self, command: AppCommand) -> Result<(), mpsc::SendError<AppCommand>> {
        self.commands.send(command)
    }

    pub fn snapshot(&self) -> Arc<AppSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Block briefly until all previously sent commands have been applied to `snapshot`.
    #[cfg_attr(windows, allow(dead_code))] // macOS shell synchronous refresh
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.commands.send(AppCommand::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(250));
        }
    }
}

pub struct AppController;

impl AppController {
    /// The receiver gets a new snapshot after every command.
    pub fn start(mut initial: AppSnapshot) -> (AppHandle, Receiver<Arc<AppSnapshot>>) {
        // The list starts with the last 24 hours, kept on disk.
        let history = crate::activity_log::trim();
        let skip = history.len().saturating_sub(MAX_RECENT_ACTIVITY);
        initial.activity = history.into_iter().skip(skip).collect();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let shared = Arc::new(RwLock::new(Arc::new(initial.clone())));
        let handle = AppHandle {
            commands: command_tx,
            snapshot: shared.clone(),
        };
        thread::Builder::new()
            .name("app-controller".to_string())
            .spawn(move || run_controller(initial, shared, command_rx, event_tx))
            .expect("spawn application controller");
        (handle, event_rx)
    }
}

fn run_controller(
    mut state: AppSnapshot,
    shared: Arc<RwLock<Arc<AppSnapshot>>>,
    commands: Receiver<AppCommand>,
    events: Sender<Arc<AppSnapshot>>,
) {
    while let Ok(command) = commands.recv() {
        if let AppCommand::Flush(tx) = command {
            let _ = tx.send(());
            continue;
        }
        let shutdown = matches!(command, AppCommand::Shutdown);
        let before = state.last_event_id;
        let before_epoch = state.activity_epoch;
        reduce(&mut state, command);
        if state.activity_epoch != before_epoch {
            crate::activity_log::clear();
        }
        if state.last_event_id != before {
            if let Some((at, line)) = state.activity.back() {
                if line.is_finished() {
                    crate::activity_log::append(*at, line);
                }
            }
        }
        let snapshot = Arc::new(state.clone());
        *shared
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::clone(&snapshot);
        let _ = events.send(snapshot);
        if shutdown {
            break;
        }
    }
}

fn clear_activity(state: &mut AppSnapshot) {
    state.activity.clear();
    state.activity_epoch = state.activity_epoch.wrapping_add(1);
}

fn reduce(state: &mut AppSnapshot, command: AppCommand) {
    match command {
        AppCommand::SetWatchFolder(path) => {
            let changed = state.watch_folder.as_ref().is_some_and(|prev| prev != &path);
            state.watch_folder = Some(path);
            if changed {
                clear_activity(state);
                state.local_files = 0;
                state.folder_bytes = 0;
                state.synced_at = 0;
            }
        }
        AppCommand::PairingStarted => {
            state.connection = ConnectionState::Connecting;
            state.pairing = true;
        }
        AppCommand::PairingEnded => {
            state.pairing = false;
            if !state.hub_connected {
                state.connection = ConnectionState::Disconnected;
            }
        }
        AppCommand::EngineStarting => {
            state.connection = ConnectionState::Connecting;
            state.work = WorkState::Scanning;
            state.stopped_at_event = state.last_event_id;
        }
        AppCommand::Paused => {
            state.stopped_at_event = state.last_event_id;
            state.work = WorkState::Idle;
            state.need_files = 0;
            state.need_bytes = 0;
            state.transfer = Transfer::default();
            state.file_pct.clear();
        }
        AppCommand::ClearActivity => {
            clear_activity(state);
        }
        AppCommand::EngineStatus(status) => {
            let was = state.work;
            state.folder_missing = status.state == EngineState::MissingFolder;
            state.hub_connected =
                !matches!(status.state, EngineState::Offline | EngineState::MissingFolder);
            state.connection = if state.hub_connected {
                ConnectionState::Connected
            } else {
                ConnectionState::Disconnected
            };
            if status.state != EngineState::Syncing {
                state.file_pct.clear();
            }
            state.need_files = status.need_files;
            state.need_bytes = status.need_bytes;
            state.transfer = status.transfer;
            state.pairing = false;
            state.work = match status.state {
                EngineState::Scanning => WorkState::Scanning,
                EngineState::Syncing => WorkState::Syncing,
                _ => WorkState::Idle,
            };
            mark_synced(state, was);
        }
        AppCommand::Activity(line) => {
            // Quick work ends without a "Syncing" state.
            if state.work == WorkState::Idle && matches!(line, Activity::File { done: true, .. }) {
                state.synced_at = unix_now();
            }
            if state.activity.back().map(|(_, last)| last) != Some(&line) {
                state.activity.push_back((unix_now(), line));
                state.last_event_id += 1;
                while state.activity.len() > MAX_RECENT_ACTIVITY {
                    state.activity.pop_front();
                }
            }
        }
        AppCommand::FileProgress(files) => state.file_pct = files,
        AppCommand::UploadOnly(on) => state.upload_only = on,
        AppCommand::FolderSize { files, bytes } => {
            state.local_files = files;
            state.folder_bytes = bytes;
        }
        AppCommand::EngineFailed => {
            state.hub_connected = false;
            state.connection = ConnectionState::ReconnectRequired;
            state.work = WorkState::PausedForReconnect;
        }
        AppCommand::Disconnected => {
            state.hub_connected = false;
            state.connection = ConnectionState::Disconnected;
            state.pairing = false;
            state.work = WorkState::Idle;
            state.folder_missing = false;
            state.local_files = 0;
            state.need_files = 0;
            state.need_bytes = 0;
            state.transfer = Transfer::default();
            state.file_pct.clear();
            state.synced_at = 0;
            state.folder_bytes = 0;
            state.upload_only = false;
            clear_activity(state);
        }
        AppCommand::Shutdown | AppCommand::Flush(_) => {}
    }
}

/// Note the time when work ends, or when the first round finds nothing to do.
fn mark_synced(state: &mut AppSnapshot, was: WorkState) {
    if state.work == WorkState::Idle
        && state.hub_connected
        && (was != WorkState::Idle || state.synced_at == 0)
    {
        state.synced_at = unix_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_maps_engine_state_and_counts() {
        let mut state = AppSnapshot::default();
        reduce(
            &mut state,
            AppCommand::EngineStatus(EngineStatus {
                state: EngineState::Syncing,
                need_files: 3,
                need_bytes: 4096,
                transfer: Transfer {
                    total_files: 10,
                    total_bytes: 8192,
                    rate_bps: 1000,
                    ..Transfer::default()
                },
            }),
        );
        assert_eq!(state.connection, ConnectionState::Connected);
        assert_eq!(state.work, WorkState::Syncing);
        assert_eq!(state.need_files, 3);
        assert_eq!(state.need_bytes, 4096);

        let status = |state| AppCommand::EngineStatus(EngineStatus { state, ..Default::default() });
        reduce(&mut state, status(EngineState::MissingFolder));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(state.folder_missing);
        reduce(&mut state, status(EngineState::Idle));
        assert_eq!(state.connection, ConnectionState::Connected);
        assert_eq!(state.work, WorkState::Idle);
        assert!(!state.folder_missing);
    }

    #[test]
    fn progress_and_eta_use_bytes() {
        let state = AppSnapshot {
            need_files: 5,
            need_bytes: 2_000,
            transfer: Transfer {
                total_files: 10,
                total_bytes: 8_000,
                rate_bps: 100,
                ..Transfer::default()
            },
            ..AppSnapshot::default()
        };
        assert_eq!(state.progress_pct(), 75);
        assert_eq!(state.eta_secs(), Some(20));
        assert_eq!(format_eta(20), "20 s left");
        assert_eq!(format_eta(600), "10 min left");
        assert_eq!(format_eta(7500), "2 h 5 min left");
    }

    /// `activity.log` from older versions must stay readable.
    #[test]
    fn activity_lines_read_back_as_written() {
        for (line, label, finished) in [
            ("Uploading a/b c.txt", "Uploading b c.txt", false),
            ("Uploaded a/b c.txt", "b c.txt", true),
            ("Downloading a.txt", "Downloading a.txt", false),
            ("Downloaded a.txt", "a.txt", true),
            ("Deleted a.txt", "a.txt deleted", true),
            ("Removed a.txt", "a.txt deleted", true),
            ("Moving a.txt", "Moving a.txt", false),
            ("Moved 12 files", "12 files", true),
            ("Waiting to upload m/a.glb", "a.glb changed, will retry", false),
            ("Waiting to download m/a.glb", "a.glb changed, will retry", false),
            ("Could not sync m/a.glb: stat: x", "Could not sync a.glb: stat: x", true),
            ("! Backup folder selected.", "Backup folder selected.", true),
        ] {
            let activity = Activity::parse(line).expect(line);
            assert_eq!(activity.to_string(), line);
            assert_eq!(activity.label(), label);
            assert_eq!(activity.is_finished(), finished, "{line}");
        }
        assert_eq!(Activity::parse("Something else"), None);
    }

    #[test]
    fn folder_summary_groups_thousands() {
        assert_eq!(folder_summary(1, 512), "1 file · 512 B");
        assert_eq!(folder_summary(1234567, 0), "1,234,567 files · 0 B");
    }

    fn uploaded(path: &str) -> AppCommand {
        AppCommand::Activity(Activity::File {
            dir: Direction::Up,
            done: true,
            path: path.into(),
        })
    }

    #[test]
    fn a_repeated_activity_line_shows_once() {
        let mut state = AppSnapshot::default();
        reduce(&mut state, uploaded("Invoices/one.pdf"));
        reduce(&mut state, uploaded("Invoices/one.pdf"));
        assert_eq!(state.activity.len(), 1);
        assert_eq!(state.last_event_id, 1);
        assert!(state.synced_at > 0);
    }

    #[test]
    fn disconnect_resets_connection_and_sync_state() {
        let mut state = AppSnapshot {
            connection: ConnectionState::Connected,
            work: WorkState::Syncing,
            hub_connected: true,
            local_files: 12,
            need_files: 3,
            need_bytes: 1024,
            synced_at: 12345,
            folder_bytes: 4096,
            upload_only: true,
            ..AppSnapshot::default()
        };
        reduce(&mut state, AppCommand::Disconnected);
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert_eq!(state.work, WorkState::Idle);
        assert!(!state.hub_connected);
        assert_eq!(state.need_files, 0);
        assert_eq!(state.synced_at, 0);
        assert_eq!(state.folder_bytes, 0);
        assert_eq!(state.connected_label(), "Connected");
        assert!(state.activity.is_empty());
        assert_eq!(state.activity_epoch, 1);
    }

    #[test]
    fn paused_stops_work_without_faking_connected_or_synced_at() {
        let mut state = AppSnapshot {
            connection: ConnectionState::Disconnected,
            work: WorkState::Syncing,
            hub_connected: false,
            need_files: 4,
            need_bytes: 2048,
            synced_at: 0,
            ..AppSnapshot::default()
        };
        reduce(&mut state, AppCommand::Paused);
        assert_eq!(state.work, WorkState::Idle);
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(!state.hub_connected);
        assert_eq!(state.need_files, 0);
        assert_eq!(state.need_bytes, 0);
        assert_eq!(state.synced_at, 0);
    }

    #[test]
    fn cloud_copies_are_not_called_an_upload() {
        let mib = 1024 * 1024;
        let detail = |transfer| AppSnapshot { transfer, ..AppSnapshot::default() }.direction_detail();
        let round = Transfer { up_total: 90 * mib, up_left: 70 * mib, ..Transfer::default() };
        let all_cloud = Transfer { cloud_left: 70 * mib, cloud_bps: 2 * mib, ..round };
        assert_eq!(detail(all_cloud), "Copying in the cloud: 70.0 MB left · 2.0 MB/s");
        let both = Transfer { cloud_left: 50 * mib, ..round };
        assert_eq!(detail(both), "Copying in the cloud: 50.0 MB left   Upload 20.0 MB left");
        assert_eq!(detail(round), "Upload 70.0 MB left");
    }

    #[test]
    fn a_stop_drops_the_files_that_were_still_moving() {
        let moving = |path: &str| {
            AppCommand::Activity(Activity::File {
                dir: Direction::Down,
                done: false,
                path: path.into(),
            })
        };
        let shown = |state: &AppSnapshot, skip| -> Vec<String> {
            state.live_activity(skip).map(|(_, line)| line.to_string()).collect()
        };
        let mut state = AppSnapshot::default();
        reduce(&mut state, uploaded("a.txt"));
        reduce(&mut state, moving("b.txt"));
        assert_eq!(shown(&state, 0), ["Uploaded a.txt", "Downloading b.txt"]);
        reduce(&mut state, AppCommand::Paused);
        assert_eq!(shown(&state, 0), ["Uploaded a.txt"]);
        reduce(&mut state, AppCommand::EngineStarting);
        reduce(&mut state, moving("c.txt"));
        assert_eq!(shown(&state, 0), ["Uploaded a.txt", "Downloading c.txt"]);
        assert_eq!(shown(&state, 1), ["Downloading c.txt"]);
    }

    #[test]
    fn clear_activity_and_watch_folder_change_bump_epoch() {
        let mut state = AppSnapshot {
            watch_folder: Some(PathBuf::from("/tmp/a")),
            local_files: 10,
            folder_bytes: 500,
            synced_at: 99,
            ..AppSnapshot::default()
        };
        reduce(&mut state, uploaded("foo.txt"));
        assert_eq!(state.activity.len(), 1);
        assert_eq!(state.activity_epoch, 0);

        reduce(&mut state, AppCommand::ClearActivity);
        assert!(state.activity.is_empty());
        assert_eq!(state.activity_epoch, 1);

        reduce(&mut state, uploaded("bar.txt"));
        reduce(&mut state, AppCommand::SetWatchFolder(PathBuf::from("/tmp/a")));
        // Same path does not clear
        assert_eq!(state.activity.len(), 1);
        assert_eq!(state.activity_epoch, 1);

        reduce(&mut state, AppCommand::SetWatchFolder(PathBuf::from("/tmp/b")));
        assert!(state.activity.is_empty());
        assert_eq!(state.activity_epoch, 2);
        assert_eq!(state.local_files, 0);
        assert_eq!(state.folder_bytes, 0);
        assert_eq!(state.synced_at, 0);
    }
}

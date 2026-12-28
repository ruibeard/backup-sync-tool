//! macOS main status window — same jobs as Windows UI, native AppKit chrome.
//! Titled NSWindow (not menu-bar popover). Close hides to menubar.

use dispatch::Queue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBezelStyle, NSBorderType,
    NSBox, NSBoxType, NSButton, NSButtonType, NSColor, NSControlSize, NSControlStateValueOff,
    NSControlStateValueOn, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSImage,
    NSAutoresizingMaskOptions, NSImageScaling, NSImageView, NSLineBreakMode, NSMenu, NSMenuItem, NSProgressIndicator, NSProgressIndicatorStyle,
    NSControlTextEditingDelegate, NSScrollView, NSTableColumn, NSTableColumnResizingOptions,
    NSTableView, NSTableViewColumnAutoresizingStyle, NSTableViewDataSource, NSTableViewDelegate,
    NSTableViewStyle, NSTextAlignment, NSTextField, NSTitlePosition, NSUnderlineStyle,
    NSUnderlineStyleAttributeName, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSNotification, NSNumber, NSObject, NSObjectProtocol,
    NSInteger, NSPoint, NSRect, NSSize, NSString, NSURL,
};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const W: f64 = 540.0;
const H: f64 = 540.0;
const PAD: f64 = 20.0;
const COL_GAP: f64 = 16.0;
const ACT_H: f64 = 294.0;
const BTN_H: f64 = 28.0;
const ROW_H: f64 = 24.0;
/// Height of the bar and the detail line, hidden while idle.
const BAND_EXTRA: f64 = 32.0;

/// AppKit y (bottom-up) for a frame given top-down.
fn top_y(y: f64, h: f64) -> f64 {
    H - y - h
}

/// Room for "Yesterday 23:10".
const TIME_W: f64 = 104.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusAction {
    OpenWatch,
    ChooseWatch,
    Pair,
    Disconnect,
    TogglePause,
    ClearActivity,
    ToggleLogin,
    ToggleAutoUpdate,
    Update,
    OpenGithub,
    OpenAuthor,
}

#[derive(Clone, Default)]
pub struct StatusSnapshot {
    pub watch_folder: String,
    pub folder_label: String,
    pub paired: bool,
    pub connected: bool,
    pub server_status: String,
    pub start_at_login: bool,
    pub auto_update: bool,
    /// Newest first, each with the Unix time it arrived.
    pub activity_lines: Vec<(u64, String)>,
    /// Percent of each file moving now, by relative path.
    pub file_pct: std::collections::HashMap<String, u8>,
    pub syncing: bool,
    pub need_files: u64,
    /// Percent done in this round.
    pub pct: u64,
    /// "12 min left", or empty.
    pub eta: String,
    pub version: String,
    pub update_available: bool,
    /// The engine is comparing files (no transfer yet).
    pub checking: bool,
    pub paused: bool,
    /// "Upload 2.0 GB left · 5 MB/s   Download 10 GB left · 20 MB/s", or empty.
    pub transfer_detail: String,
    /// "Comparing 120 of 3400 files · …" while hashing, or empty.
    pub check_detail: String,
    pub check_pct: u64,
    /// Engine started, server not answered yet: not an error.
    pub connecting: bool,
    /// Unix time the folder was last fully in sync; 0 = not yet.
    pub synced_at: u64,
    /// "1,234 files · 2.3 GB", or empty before the first count.
    pub folder_summary: String,
    /// A pairing request is open (QR code showing or being fetched).
    pub pairing: bool,
}

type ActionFn = Arc<dyn Fn(StatusAction) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
    /// Upload, download or delete; `done` is false while it moves.
    File(crate::app::Direction, bool),
    Error,
    Info,
}

/// One activity row, as on Windows.
#[derive(Clone, PartialEq, Eq)]
struct Row {
    kind: RowKind,
    label: String,
    /// Path under the watch folder; double-click opens it.
    path: Option<String>,
    /// When it finished. Rows still running show no time.
    at: Option<u64>,
    /// Percent done while the file moves.
    pct: Option<u8>,
}

struct Widgets {
    window: Retained<NSWindow>,
    #[allow(dead_code)]
    target: Retained<StatusTarget>,
    watch: Retained<NSTextField>,
    size: Retained<NSTextField>,
    server_icon: Retained<NSImageView>,
    server_title: Retained<NSTextField>,
    server_detail: Retained<NSTextField>,
    pair: Retained<NSButton>,
    head: Retained<NSTextField>,
    pct: Retained<NSTextField>,
    pause_btn: Retained<NSButton>,
    bar: Retained<NSProgressIndicator>,
    detail: Retained<NSTextField>,
    eta: Retained<NSTextField>,
    table: Retained<NSTableView>,
    caption: Retained<NSTextField>,
    scroll: Retained<NSScrollView>,
    login: Retained<NSButton>,
    auto_update: Retained<NSButton>,
    version: Retained<NSTextField>,
    update_btn: Retained<NSButton>,
    more: Retained<NSButton>,
    folder_icon: Retained<NSButton>,
    folder_path: RefCell<String>,
    list_sep: Retained<NSBox>,
    empty: Retained<NSTextField>,
    change: Retained<NSButton>,
    /// Header, sync band and activity: hidden while the guide shows.
    main: Retained<NSView>,
    guide: Guide,
}

/// First-run setup guide: while this Mac is not paired it is all the window
/// shows above the footer. Same words and layout as Windows
/// (`crate::setup_guide`).
struct Guide {
    view: Retained<NSView>,
    circles: [Retained<NSImageView>; 2],
    titles: [Retained<NSTextField>; 2],
    bodies: [Retained<NSTextField>; 2],
    paths: [Retained<NSTextField>; 2],
    buttons: [Retained<NSButton>; 2],
}

/// Footer: its separator line and everything below it.
const FOOTER_H: f64 = H - (150.0 + ACT_H + 12.0);
/// Guide area above the footer. While the guide shows, the window shrinks
/// to fit it (as on Windows) instead of keeping the activity list's height.
const GUIDE_AREA_H: f64 = crate::setup_guide::layout::HEIGHT + GUIDE_MARGIN_Y * 2.0;
/// Least space above and below the guide block.
const GUIDE_MARGIN_Y: f64 = 36.0;
/// Left edge of the guide block.
const GUIDE_X: f64 = 48.0;

struct Live {
    widgets: Widgets,
    on_action: ActionFn,
}

thread_local! {
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
    /// Rows the table shows. Separate from LIVE: the table reads it during reloadData.
    static ROWS: RefCell<Vec<Row>> = const { RefCell::new(Vec::new()) };
    static ROOT: RefCell<String> = const { RefCell::new(String::new()) };
}
static OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct StatusTargetIvars;

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "BstStatusTarget"]
    #[ivars = StatusTargetIvars]
    struct StatusTarget;

    unsafe impl NSObjectProtocol for StatusTarget {}

    impl StatusTarget {
        #[unsafe(method(actOpen:))]
        fn act_open(&self, _: Option<&AnyObject>) {
            fire(StatusAction::OpenWatch);
        }
        #[unsafe(method(actChoose:))]
        fn act_choose(&self, _: Option<&AnyObject>) {
            fire(StatusAction::ChooseWatch);
        }
        #[unsafe(method(actPair:))]
        fn act_pair(&self, _: Option<&AnyObject>) {
            fire(StatusAction::Pair);
        }
        #[unsafe(method(actDisconnect:))]
        fn act_disconnect(&self, _: Option<&AnyObject>) {
            fire(StatusAction::Disconnect);
        }
        #[unsafe(method(actPause:))]
        fn act_pause(&self, _: Option<&AnyObject>) {
            fire(StatusAction::TogglePause);
        }
        #[unsafe(method(actLogin:))]
        fn act_login(&self, _: Option<&AnyObject>) {
            fire(StatusAction::ToggleLogin);
        }
        #[unsafe(method(actAuto:))]
        fn act_auto(&self, _: Option<&AnyObject>) {
            fire(StatusAction::ToggleAutoUpdate);
        }
        #[unsafe(method(actMore:))]
        fn act_more(&self, _: Option<&AnyObject>) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let menu = NSMenu::new(mtm);
            let target_obj = unsafe { &*(self as *const StatusTarget as *const AnyObject) };
            let reconnect = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str("Reconnect Server…"),
                    Some(sel!(actPair:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { reconnect.setTarget(Some(target_obj)) };
            menu.addItem(&reconnect);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            let disconnect = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str("Disconnect…"),
                    Some(sel!(actDisconnect:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { disconnect.setTarget(Some(target_obj)) };
            menu.addItem(&disconnect);

            let anchor = LIVE.with(|c| c.borrow().as_ref().map(|l| l.widgets.more.clone()));
            if let Some(btn) = anchor {
                let h = btn.bounds().size.height;
                menu.popUpMenuPositioningItem_atLocation_inView(
                    None,
                    NSPoint::new(0.0, h + 4.0),
                    Some(&*btn as &NSView),
                );
            }
        }
        #[unsafe(method(actUpdate:))]
        fn act_update(&self, _: Option<&AnyObject>) {
            fire(StatusAction::Update);
        }
        #[unsafe(method(actGithub:))]
        fn act_github(&self, _: Option<&AnyObject>) {
            fire(StatusAction::OpenGithub);
        }
        #[unsafe(method(actAuthor:))]
        fn act_author(&self, _: Option<&AnyObject>) {
            fire(StatusAction::OpenAuthor);
        }
        #[unsafe(method(actReveal:))]
        fn act_reveal(&self, _: Option<&AnyObject>) {
            let row = LIVE.with(|c| c.borrow().as_ref().map(|l| l.widgets.table.clickedRow()));
            if let Some(row) = row.filter(|r| *r >= 0) {
                reveal_row(row as usize);
            }
        }
        #[unsafe(method(actClearActivity:))]
        fn act_clear_activity(&self, _: Option<&AnyObject>) {
            fire(StatusAction::ClearActivity);
        }
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            let action = item.action();
            if action == Some(sel!(actReveal:)) {
                let row = LIVE.with(|c| c.borrow().as_ref().map(|l| l.widgets.table.clickedRow()));
                row.filter(|r| *r >= 0)
                    .and_then(|r| row_url(r as usize))
                    .is_some()
            } else if action == Some(sel!(actClearActivity:)) {
                ROWS.with(|r| !r.borrow().is_empty())
            } else {
                true
            }
        }
        #[unsafe(method(actRow:))]
        fn act_row(&self, sender: Option<&AnyObject>) {
            let Some(sender) = sender else { return };
            let row: NSInteger = unsafe { msg_send![sender, clickedRow] };
            if row >= 0 {
                open_row(row as usize);
            }
        }
    }

    unsafe impl NSControlTextEditingDelegate for StatusTarget {}

    unsafe impl NSTableViewDataSource for StatusTarget {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table: &NSTableView) -> NSInteger {
            ROWS.with(|r| r.borrow().len() as NSInteger)
        }
    }

    unsafe impl NSTableViewDelegate for StatusTarget {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for(
            &self,
            _table: &NSTableView,
            column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            let mtm = self.mtm();
            let col = column.map(|c| c.identifier().to_string()).unwrap_or_default();
            Some(cell(mtm, &col, row))
        }
    }

    unsafe impl NSWindowDelegate for StatusTarget {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _: Option<&AnyObject>) -> bool {
            // Hide to menubar (Windows parity) — keep widgets alive.
            LIVE.with(|c| {
                if let Some(live) = c.borrow().as_ref() {
                    live.widgets.window.orderOut(None);
                }
            });
            OPEN.store(false, Ordering::SeqCst);
            // Changing activation policy can synchronously close windows. Wait
            // until AppKit has returned from this delegate callback.
            Queue::main().exec_async(crate::macos::notify::restore_accessory_policy);
            false
        }
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _: &NSNotification) {
            // Releasing the retained NSWindow inside this callback aborts in
            // _finishClosingWindow. Clear it on the next main-queue turn.
            Queue::main().exec_async(|| {
                LIVE.with(|cell| {
                    if let Ok(mut live) = cell.try_borrow_mut() {
                        *live = None;
                    }
                });
            });
            OPEN.store(false, Ordering::SeqCst);
        }
    }
);

fn fire(action: StatusAction) {
    let cb = LIVE.with(|c| c.borrow().as_ref().map(|l| l.on_action.clone()));
    if let Some(cb) = cb {
        cb(action);
    }
}

/// One table cell, centered in the row height.
fn cell(mtm: MainThreadMarker, col: &str, row: NSInteger) -> Retained<NSView> {
    let f = cell_text(mtm, col, row);
    let h = f.fittingSize().height.ceil();
    let wrap = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, 100.0, ROW_H));
    wrap.setAutoresizesSubviews(true);
    f.setFrame(rect(0.0, ((ROW_H - h) / 2.0).floor(), 100.0, h));
    f.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
    wrap.addSubview(&f);
    wrap
}

/// The text of one cell: icon, label or time column of an activity row.
fn cell_text(mtm: MainThreadMarker, col: &str, row: NSInteger) -> Retained<NSTextField> {
    let r = ROWS.with(|rows| rows.borrow().get(row.max(0) as usize).cloned());
    let f = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    f.setFont(Some(&NSFont::systemFontOfSize(12.0)));
    f.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    let Some(r) = r else {
        if col == "label" {
            f.setStringValue(&NSString::from_str("No recent activity"));
            f.setTextColor(Some(&NSColor::secondaryLabelColor()));
        }
        return f;
    };
    let (icon, tint) = match r.kind {
        // Green when done, grey while it moves.
        RowKind::File(dir, true) => (dir.icon(), crate::macos::brand::green()),
        RowKind::File(dir, false) => (dir.icon(), NSColor::secondaryLabelColor()),
        RowKind::Error => ("!", NSColor::systemRedColor()),
        RowKind::Info => ("i", NSColor::secondaryLabelColor()),
    };
    if col == "icon" {
        f.setStringValue(&NSString::from_str(icon));
        f.setAlignment(NSTextAlignment::Center);
        f.setTextColor(Some(&tint));
    } else if col == "time" {
        if let Some(at) = r.at {
            f.setStringValue(&NSString::from_str(&crate::app::time_label(at)));
        } else if let Some(pct) = r.pct {
            f.setStringValue(&NSString::from_str(&format!("{pct}%")));
        }
        f.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        f.setAlignment(NSTextAlignment::Right);
        f.setTextColor(Some(&NSColor::secondaryLabelColor()));
    } else {
        f.setStringValue(&NSString::from_str(&r.label));
        let color = match r.kind {
            RowKind::Info => NSColor::secondaryLabelColor(),
            RowKind::Error => NSColor::systemRedColor(),
            _ => NSColor::labelColor(),
        };
        f.setTextColor(Some(&color));
        if let Some(path) = &r.path {
            f.setToolTip(Some(&NSString::from_str(path)));
        }
    }
    f
}

/// Activity lines (newest first) to rows, the same rules as Windows:
/// one row per file with its latest state, files moving now on top.
fn rows_from(lines: &[(u64, String)], file_pct: &std::collections::HashMap<String, u8>) -> Vec<Row> {
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for (at, line) in lines {
        use crate::app::Activity;
        let (kind, label, path) = match crate::app::parse_activity(line) {
            Some(Activity::File { dir, done, path }) => (
                RowKind::File(dir, done),
                dir.label(done, crate::app::file_name(path)),
                Some(path),
            ),
            Some(Activity::Waiting { dir, path }) => (
                RowKind::File(dir, false),
                format!("{} changed, will retry", crate::app::file_name(path)),
                Some(path),
            ),
            Some(Activity::Failed { path, reason }) => (
                RowKind::Error,
                crate::app::failed_label(path, reason),
                Some(path),
            ),
            Some(Activity::Info(m)) => (RowKind::Info, m.to_string(), None),
            None => continue,
        };
        if let Some(p) = path {
            if !seen.insert(p.to_string()) {
                continue;
            }
        }
        let running = matches!(kind, RowKind::File(_, false));
        rows.push(Row {
            kind,
            label,
            path: path.map(str::to_string),
            at: (!running).then_some(*at),
            pct: path.filter(|_| running).and_then(|p| file_pct.get(p)).copied(),
        });
    }
    rows.sort_by_key(|r| r.pct.is_none());
    rows
}

/// Open the file of a row. If it is gone, open the nearest folder that exists.
fn open_row(row: usize) {
    if let Some(url) = row_url(row) {
        let _ = objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// Show the file of a row selected in Finder.
fn reveal_row(row: usize) {
    if let Some(url) = row_url(row) {
        objc2_app_kit::NSWorkspace::sharedWorkspace()
            .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
    }
}

/// The file of a row. If it is gone, the nearest folder that exists.
fn row_url(row: usize) -> Option<Retained<NSURL>> {
    let rel = ROWS.with(|r| r.borrow().get(row).and_then(|r| r.path.clone()))?;
    let root = ROOT.with(|r| r.borrow().clone());
    if root.trim().is_empty() {
        return None;
    }
    let root = std::path::PathBuf::from(root.trim());
    let mut target = root.join(&rel);
    while !target.exists() {
        match target.parent() {
            Some(p) if p.starts_with(&root) => target = p.to_path_buf(),
            _ => return None,
        }
    }
    Some(NSURL::fileURLWithPath(&NSString::from_str(&target.to_string_lossy())))
}

pub fn is_open() -> bool {
    OPEN.load(Ordering::SeqCst)
}

/// Actual AppKit visibility, used before changing the app activation policy.
/// If LIVE is currently borrowed, conservatively report visible.
pub fn is_visible() -> bool {
    if MainThreadMarker::new().is_none() {
        return OPEN.load(Ordering::SeqCst);
    }
    LIVE.with(|c| {
        c.try_borrow()
            .ok()
            .and_then(|slot| slot.as_ref().map(|live| live.widgets.window.isVisible()))
            .unwrap_or(true)
    })
}

pub fn close() {
    let run = || {
        LIVE.with(|c| {
            if let Some(live) = c.borrow().as_ref() {
                live.widgets.window.orderOut(None);
            }
        });
        OPEN.store(false, Ordering::SeqCst);
        Queue::main().exec_async(crate::macos::notify::restore_accessory_policy);
    };
    if MainThreadMarker::new().is_some() {
        run();
    } else {
        Queue::main().exec_async(run);
    }
}

pub fn show(snapshot: StatusSnapshot, on_action: ActionFn) {
    let run = move || show_main(snapshot, on_action);
    if MainThreadMarker::new().is_some() {
        run();
    } else {
        Queue::main().exec_async(run);
    }
}

pub fn refresh(snapshot: StatusSnapshot) {
    let run = move || {
        LIVE.with(|c| {
            if let Some(live) = c.borrow().as_ref() {
                paint(&live.widgets, &snapshot);
            }
        });
    };
    if MainThreadMarker::new().is_some() {
        run();
    } else {
        Queue::main().exec_async(run);
    }
}

pub fn open_url(url: &str) {
    let url = url.to_string();
    Queue::main().exec_async(move || {
        if let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(&url)) {
            let _ = objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&nsurl);
        }
    });
}

fn show_main(snapshot: StatusSnapshot, on_action: ActionFn) {
    let mtm = MainThreadMarker::new().expect("status window on main");
    let app = NSApplication::sharedApplication(mtm);
    // Regular while window visible so it can take focus like a real Mac app.
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    // `activate` is macOS 14+ but this app supports macOS 12.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    let focused = LIVE.with(|c| {
        let mut slot = c.borrow_mut();
        if let Some(live) = slot.as_mut() {
            live.on_action = on_action.clone();
            paint(&live.widgets, &snapshot);
            live.widgets.window.makeKeyAndOrderFront(None);
            live.widgets.window.makeFirstResponder(None);
            true
        } else {
            false
        }
    });
    if focused {
        OPEN.store(true, Ordering::SeqCst);
        return;
    }

    let widgets = build(mtm);
    paint(&widgets, &snapshot);
    widgets.table.scrollRowToVisible(0);
    widgets.window.center();
    widgets.window.makeKeyAndOrderFront(None);
    // No focus ring on the first button.
    widgets.window.makeFirstResponder(None);
    OPEN.store(true, Ordering::SeqCst);
    crate::logs::append("status window showing");
    LIVE.with(|c| *c.borrow_mut() = Some(Live { widgets, on_action }));
}

fn set_text(f: &NSTextField, s: &str) {
    if f.stringValue().to_string() != s {
        f.setStringValue(&NSString::from_str(s));
    }
}

fn paint(ui: &Widgets, s: &StatusSnapshot) {
    let trimmed = s.watch_folder.trim();
    let folder_exists = crate::config::watch_folder_is_valid(trimmed);
    ROOT.with(|r| *r.borrow_mut() = if folder_exists { trimmed.to_string() } else { String::new() });
    let watch = if folder_exists {
        trimmed
    } else {
        "Choose a folder to back up…"
    };
    set_text(&ui.watch, watch);
    ui.watch.setToolTip(Some(&NSString::from_str(watch)));
    // The real Finder icon of the folder (custom icons too); fall back to a
    // generic folder icon when unset or missing on disk.
    let icon_key = format!("{}|{}", trimmed, folder_exists);
    if *ui.folder_path.borrow() != icon_key {
        *ui.folder_path.borrow_mut() = icon_key;
        let img = if folder_exists {
            Some(
                objc2_app_kit::NSWorkspace::sharedWorkspace()
                    .iconForFile(&NSString::from_str(trimmed)),
            )
        } else {
            let generic =
                "/System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/GenericFolderIcon.icns";
            if std::path::Path::new(generic).exists() {
                NSImage::initWithContentsOfFile(
                    NSImage::alloc(),
                    &NSString::from_str(generic),
                )
            } else {
                NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str("folder"),
                    Some(&NSString::from_str("Folder")),
                )
            }
        };
        if let Some(img) = img {
            ui.folder_icon.setImage(Some(&img));
        }
        ui.folder_icon.setToolTip(Some(&NSString::from_str(if folder_exists {
            "Open in Finder"
        } else {
            "Choose a folder to back up"
        })));
        set_link_title(
            &ui.change,
            if folder_exists { "Change…" } else { "Choose…" },
            NSColor::linkColor(),
        );
    }
    let summary = if folder_exists {
        s.folder_summary.as_str()
    } else {
        ""
    };
    set_text(&ui.size, summary);
    ui.size.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let used = if summary.is_empty() {
        0.0
    } else {
        ui.size.fittingSize().width + 6.0
    };
    let f = ui.size.frame();
    ui.change.setFrame(rect(f.origin.x + used, f.origin.y - 1.0, 64.0, 18.0));

    let lower = s.server_status.to_ascii_lowercase();
    let (sym, tint, title, detail) = if s.connecting {
        let title = if s.folder_label.trim().is_empty() {
            "Server"
        } else {
            s.folder_label.as_str()
        };
        ("icloud", NSColor::secondaryLabelColor(), title, "Connecting…")
    } else if s.connected {
        let title = if s.folder_label.trim().is_empty() {
            "Backup destination"
        } else {
            s.folder_label.as_str()
        };
        ("checkmark.icloud.fill", crate::macos::brand::green(), title, s.server_status.as_str())
    } else {
        let detail = if lower.contains("pair")
            || lower.contains("reconnect")
            || lower.contains("connecting")
            || lower.contains("offline")
            || lower.contains("watch folder")
        {
            s.server_status.as_str()
        } else {
            "Not connected"
        };
        ("exclamationmark.icloud.fill", NSColor::systemRedColor(), "Server", detail)
    };
    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(sym),
        Some(&NSString::from_str(title)),
    ) {
        ui.server_icon.setImage(Some(&img));
    }
    ui.server_icon.setContentTintColor(Some(&tint));
    set_text(&ui.server_title, title);
    set_text(&ui.server_detail, detail);

    let linked = s.connected || s.connecting;
    ui.pair.setHidden(linked);
    ui.server_title.setHidden(!linked);
    ui.server_detail.setHidden(!linked);
    ui.server_icon.setHidden(!linked);
    ui.more.setHidden(!s.paired);
    let pair_w = 140.0;
    let pair_x = if s.paired {
        W - PAD - 28.0 - 8.0 - pair_w
    } else {
        W - PAD - pair_w
    };
    let pair_frame = rect(pair_x, top_y(20.0, BTN_H), pair_w, BTN_H);
    if ui.pair.frame() != pair_frame {
        ui.pair.setFrame(pair_frame);
    }
    let pair_title = if s.paired || lower.contains("reconnect") {
        "Reconnect Server"
    } else {
        "Connect Server"
    };
    if ui.pair.title().to_string() != pair_title {
        ui.pair.setTitle(&NSString::from_str(pair_title));
    }

    // Sync band: same states and words as Windows.
    let moving = s.syncing && !s.checking;
    // Not paired: "Connecting…" is the pairing request, not a sync check.
    let busy = s.paired && (moving || s.checking || s.connecting);
    let head = if s.paused {
        "Paused".to_string()
    } else if !s.paired || (!s.connected && !s.connecting) {
        detail.to_string()
    } else if s.connecting {
        "Connecting…".to_string()
    } else if s.checking {
        "Checking…".to_string()
    } else if moving {
        format!("Syncing {} file(s)", s.need_files)
    } else {
        "All synced".to_string()
    };
    set_text(&ui.head, &head);
    let all_synced = head == "All synced";
    let checking_known = s.checking && !s.check_detail.is_empty();
    // Done: no bar and no "100%" (that reads as still finishing). Say when.
    let (font, color) = if all_synced {
        (NSFont::systemFontOfSize(12.0), NSColor::secondaryLabelColor())
    } else {
        (NSFont::boldSystemFontOfSize(13.0), NSColor::labelColor())
    };
    ui.pct.setFont(Some(&font));
    ui.pct.setTextColor(Some(&color));
    ui.pause_btn.setHidden(!s.paired);
    let pause_title = if s.paused { "Resume" } else { "Pause" };
    if ui.pause_btn.title().to_string() != pause_title {
        ui.pause_btn.setTitle(&NSString::from_str(pause_title));
    }
    let pct_x = if s.paired {
        W - PAD - 86.0 - 170.0
    } else {
        W - PAD - 170.0
    };
    let pct_frame = rect(pct_x, top_y(80.0, 20.0), 170.0, 20.0);
    if ui.pct.frame() != pct_frame {
        ui.pct.setFrame(pct_frame);
    }
    ui.bar.setHidden(!busy);
    set_text(
        &ui.pct,
        &if all_synced && s.synced_at > 0 {
            format!(
                "Last sync {}",
                crate::app::time_label(s.synced_at)
            )
        } else if all_synced {
            String::new()
        } else if moving {
            format!("{}%", s.pct)
        } else if checking_known {
            format!("{}%", s.check_pct)
        } else {
            String::new()
        },
    );
    // Moving bar only while nothing can be counted yet (listing, folder scan).
    let indeterminate = s.checking && !s.paused && !checking_known;
    if ui.bar.isIndeterminate() != indeterminate {
        ui.bar.setIndeterminate(indeterminate);
    }
    if indeterminate {
        unsafe { ui.bar.startAnimation(None) };
    } else {
        unsafe { ui.bar.stopAnimation(None) };
        ui.bar.setDoubleValue(if checking_known {
            s.check_pct as f64
        } else if moving {
            s.pct as f64
        } else {
            0.0
        });
    }
    let detail_text = if s.checking && !s.check_detail.is_empty() {
        s.check_detail.clone()
    } else if moving {
        if !s.transfer_detail.is_empty() {
            s.transfer_detail.clone()
        } else if s.need_files > 0 {
            format!("{} file(s) left", s.need_files)
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    set_text(&ui.detail, &detail_text);
    // While idle the band is one line: the list moves up into the space of
    // the bar and the detail line.
    let shift = if busy { 0.0 } else { BAND_EXTRA };
    let cap_frame = rect(PAD, top_y(150.0 - shift, 16.0), 200.0, 16.0);
    if ui.caption.frame() != cap_frame {
        ui.caption.setFrame(cap_frame);
        ui.scroll.setFrame(rect(PAD, top_y(150.0 - shift, ACT_H + shift), W - PAD * 2.0, ACT_H + shift));
        ui.list_sep.setFrame(rect(PAD, top_y(142.0 - shift, 1.0), W - PAD * 2.0, 1.0));
        ui.empty.setFrame(rect(PAD, top_y(150.0 - shift + (ACT_H + shift) / 2.0 - 10.0, 20.0), W - PAD * 2.0, 20.0));
    }
    ui.detail.setHidden(!busy);
    ui.eta.setHidden(!busy);
    set_text(&ui.eta, if moving { &s.eta } else { "" });

    let rows = rows_from(&s.activity_lines, &s.file_pct);
    let changed = ROWS.with(|r| {
        let mut r = r.borrow_mut();
        if *r == rows {
            false
        } else {
            *r = rows;
            true
        }
    });
    ui.empty.setHidden(ROWS.with(|r| !r.borrow().is_empty()));
    paint_guide(ui, s, !s.paired, folder_exists);
    if changed {
        ui.table.reloadData();
        // Rows move on every update: a kept selection would point at another file.
        unsafe { ui.table.deselectAll(None) };
    }

    ui.login.setState(if s.start_at_login {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    ui.auto_update.setState(if s.auto_update {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    set_text(&ui.version, &format!("v{}", s.version));
    ui.update_btn.setHidden(!s.update_available);
}

fn guide_top() -> f64 {
    crate::setup_guide::layout::block_top(GUIDE_AREA_H, GUIDE_MARGIN_Y)
}

/// Top-down y inside the guide area to AppKit's bottom-up y.
fn guide_y(y: f64, h: f64) -> f64 {
    GUIDE_AREA_H - y - h
}

/// Window height: just the guide and footer while not paired, full height
/// once paired. The top edge stays put; views keep their bottom-up frames,
/// so the footer stays at the bottom and the hidden header is clipped.
fn fit_window(ui: &Widgets, on: bool) {
    let want = if on { FOOTER_H + GUIDE_AREA_H } else { H };
    let frame = ui.window.frame();
    let content = ui.window.contentRectForFrameRect(frame);
    let delta = want - content.size.height;
    if delta.abs() < 0.5 {
        return;
    }
    let mut f = frame;
    f.origin.y -= delta;
    f.size.height += delta;
    ui.window.setFrame_display(f, true);
}

fn paint_guide(ui: &Widgets, s: &StatusSnapshot, on: bool, folder_ok: bool) {
    use crate::setup_guide::{layout as gl, StepAction};
    let g = &ui.guide;
    g.view.setHidden(!on);
    ui.main.setHidden(on);
    fit_window(ui, on);
    // Return goes to the guide's blue button while it shows.
    let pair_key = if on { "" } else { "\r" };
    if ui.pair.keyEquivalent().to_string() != pair_key {
        ui.pair.setKeyEquivalent(&NSString::from_str(pair_key));
    }
    if !on {
        for b in &g.buttons {
            b.setKeyEquivalent(&NSString::from_str(""));
        }
        return;
    }
    let guide = crate::setup_guide::setup_guide(&s.watch_folder, folder_ok, None, s.pairing);
    let top = guide_top();
    for (i, step) in guide.steps.iter().enumerate() {
        let (sym, tint) = if step.done {
            ("checkmark.circle.fill", crate::macos::brand::green())
        } else if step.current {
            (if i == 0 { "1.circle.fill" } else { "2.circle.fill" }, NSColor::controlAccentColor())
        } else {
            (if i == 0 { "1.circle" } else { "2.circle" }, NSColor::tertiaryLabelColor())
        };
        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(sym),
            Some(&NSString::from_str(step.title)),
        ) {
            g.circles[i].setImage(Some(&img));
        }
        g.circles[i].setContentTintColor(Some(&tint));
        set_text(&g.titles[i], step.title);
        let reached = step.done || step.current;
        let title_color = if reached {
            NSColor::labelColor()
        } else {
            NSColor::tertiaryLabelColor()
        };
        g.titles[i].setTextColor(Some(&title_color));
        set_text(&g.bodies[i], step.note);
        g.bodies[i].setHidden(step.note.is_empty());
        let body_color = if reached {
            NSColor::secondaryLabelColor()
        } else {
            NSColor::tertiaryLabelColor()
        };
        g.bodies[i].setTextColor(Some(&body_color));
        set_text(&g.paths[i], &step.path);
        g.paths[i].setToolTip(Some(&NSString::from_str(&step.path)));
        g.paths[i].setHidden(step.path.is_empty());

        let btn = &g.buttons[i];
        let Some(spec) = step.button else {
            btn.setHidden(true);
            btn.setKeyEquivalent(&NSString::from_str(""));
            continue;
        };
        btn.setHidden(false);
        if btn.title().to_string() != spec.label {
            btn.setTitle(&NSString::from_str(spec.label));
        }
        // Blue (default button) for the next thing to do; grey otherwise.
        let key = if spec.primary { "\r" } else { "" };
        if btn.keyEquivalent().to_string() != key {
            btn.setKeyEquivalent(&NSString::from_str(key));
        }
        let action = match spec.action {
            StepAction::ChooseFolder => sel!(actChoose:),
            StepAction::ShowQr => sel!(actPair:),
        };
        unsafe { btn.setAction(Some(action)) };
        let y = top + gl::STEP_Y[i] + gl::button_y(step.has_line());
        // Large push buttons draw their bezel 1 pt inside the frame: line the
        // bezel up with the text above.
        let frame = rect(
            GUIDE_X + gl::TEXT_X - 1.0,
            guide_y(y - 2.0, gl::BTN_H + 4.0),
            gl::BTN_W + 12.0,
            gl::BTN_H + 4.0,
        );
        if btn.frame() != frame {
            btn.setFrame(frame);
        }
    }
}

fn build_guide(mtm: MainThreadMarker, target: &StatusTarget, root: &NSView) -> Guide {
    use crate::setup_guide::layout as gl;
    let view = NSView::new(mtm);
    view.setFrame(rect(0.0, FOOTER_H, W, GUIDE_AREA_H));
    view.setHidden(true);
    let top = guide_top();
    let block_w = W - GUIDE_X * 2.0;

    let icon = NSImageView::new(mtm);
    icon.setFrame(rect(GUIDE_X, guide_y(top, gl::ICON), gl::ICON, gl::ICON));
    icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    if let Some(img) = NSImage::imageNamed(&NSString::from_str("NSApplicationIcon")) {
        icon.setImage(Some(&img));
    }
    view.addSubview(&icon);
    let head_w = block_w - gl::HEAD_X;
    let heading = label(
        mtm,
        crate::setup_guide::HEADING,
        rect(GUIDE_X + gl::HEAD_X, guide_y(top + gl::HEAD_Y, gl::HEAD_H), head_w, gl::HEAD_H),
        22.0,
        true,
    );
    view.addSubview(&heading);

    let text_x = GUIDE_X + gl::TEXT_X;
    let text_w = block_w - gl::TEXT_X;
    let mk_step = |y: f64| {
        let circle = NSImageView::new(mtm);
        circle.setFrame(rect(GUIDE_X, guide_y(y, gl::CIRCLE), gl::CIRCLE, gl::CIRCLE));
        circle.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        view.addSubview(&circle);
        let title = label(
            mtm,
            "",
            rect(text_x, guide_y(y + gl::TITLE_Y, gl::TITLE_H), text_w, gl::TITLE_H),
            15.0,
            true,
        );
        view.addSubview(&title);
        let body = label(
            mtm,
            "",
            rect(text_x, guide_y(y + gl::LINE_Y, gl::LINE_H), text_w, gl::LINE_H),
            13.0,
            false,
        );
        body.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        view.addSubview(&body);
        let path = label(
            mtm,
            "",
            rect(text_x, guide_y(y + gl::LINE_Y, gl::LINE_H), text_w, gl::LINE_H),
            13.0,
            false,
        );
        path.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        path.setHidden(true);
        view.addSubview(&path);
        let btn = button(mtm, target, "", sel!(actPair:), rect(text_x, 0.0, gl::BTN_W, gl::BTN_H));
        btn.setControlSize(NSControlSize::Large);
        btn.setHidden(true);
        view.addSubview(&btn);
        (circle, title, body, path, btn)
    };
    let (c0, t0, b0, p0, k0) = mk_step(top + gl::STEP_Y[0]);
    let (c1, t1, b1, p1, k1) = mk_step(top + gl::STEP_Y[1]);
    root.addSubview(&view);
    Guide {
        view,
        circles: [c0, c1],
        titles: [t0, t1],
        bodies: [b0, b1],
        paths: [p0, p1],
        buttons: [k0, k1],
    }
}

fn build(mtm: MainThreadMarker) -> Widgets {
    let target: Retained<StatusTarget> = unsafe {
        msg_send![
            super(StatusTarget::alloc(mtm).set_ivars(StatusTargetIvars)),
            init
        ]
    };

    let style =
        NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect(0.0, 0.0, W, H),
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str("Backup Sync Tool"));
    window.setDelegate(Some(ProtocolObject::from_ref(&*target)));

    let root = NSView::new(mtm);
    root.setFrame(rect(0.0, 0.0, W, H));
    window.setContentView(Some(&root));
    // Header, band and activity live in `main` so the setup guide can take
    // their place in one step. Same frame as root: same coordinates.
    let main = NSView::new(mtm);
    main.setFrame(rect(0.0, 0.0, W, H));
    root.addSubview(&main);

    let inner = W - PAD * 2.0;
    let col_w = (inner - COL_GAP) / 2.0;
    let left_x = PAD;
    let right_x = PAD + col_w + COL_GAP;
    // Layout is written top-down: `top(y, h)` turns it into AppKit's bottom-up y.
    let top = |y: f64, h: f64| H - y - h;

    // —— Header: folder on the left, server on the right, "⋯" for actions ——
    let _ = (col_w, left_x, right_x);
    // Click the folder to open it in Finder.
    let folder_icon = NSButton::new(mtm);
    folder_icon.setBordered(false);
    folder_icon.setRefusesFirstResponder(true);
    folder_icon.setFrame(rect(PAD - 2.0, top(15.0, 38.0), 38.0, 38.0));
    folder_icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    folder_icon.setToolTip(Some(&NSString::from_str("Open in Finder")));
    unsafe {
        folder_icon.setTarget(Some(&*(&*target as *const StatusTarget as *const AnyObject)));
        folder_icon.setAction(Some(sel!(actOpen:)));
    }
    main.addSubview(&folder_icon);

    let text_x = PAD + 44.0;
    let right_w = 170.0;
    let more_w = 28.0;
    let text_w = inner - 44.0 - right_w - more_w - 16.0;
    let watch = label(mtm, "", rect(text_x, top(16.0, 18.0), text_w, 18.0), 13.0, true);
    watch.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    main.addSubview(&watch);
    let size = label(mtm, "", rect(text_x, top(36.0, 16.0), text_w, 16.0), 11.0, false);
    size.setTextColor(Some(&NSColor::secondaryLabelColor()));
    main.addSubview(&size);
    // "Change…" sits right after the size text; paint() moves it.
    let change = link_btn_colored(mtm, &target, "Change…", sel!(actChoose:), rect(text_x, top(35.0, 18.0), 60.0, 18.0), NSColor::linkColor());
    main.addSubview(&change);

    // Server: name, then a small cloud and the state.
    let rx = W - PAD - more_w - 8.0 - right_w;
    let server_title = label(mtm, "Server", rect(rx, top(16.0, 18.0), right_w, 18.0), 13.0, true);
    server_title.setAlignment(NSTextAlignment::Right);
    main.addSubview(&server_title);
    let server_detail = label(mtm, "", rect(rx, top(36.0, 16.0), right_w - 18.0, 16.0), 11.0, false);
    server_detail.setAlignment(NSTextAlignment::Right);
    server_detail.setTextColor(Some(&NSColor::secondaryLabelColor()));
    main.addSubview(&server_detail);
    let server_icon = NSImageView::new(mtm);
    server_icon.setFrame(rect(rx + right_w - 14.0, top(37.0, 14.0), 14.0, 14.0));
    server_icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    main.addSubview(&server_icon);

    // Shown only when not connected; covers the server text.
    let pair_w = 140.0;
    let pair = button(
        mtm,
        &target,
        "Connect Server",
        sel!(actPair:),
        rect(rx + right_w - pair_w, top(20.0, BTN_H), pair_w, BTN_H),
    );
    pair.setKeyEquivalent(&NSString::from_str("\r"));
    main.addSubview(&pair);

    let more = NSButton::new(mtm);
    more.setBordered(false);
    more.setRefusesFirstResponder(true);
    more.setFrame(rect(W - PAD - more_w + 5.0, top(24.0, 20.0), 20.0, 20.0));
    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("ellipsis.circle"),
        Some(&NSString::from_str("Server actions")),
    ) {
        more.setImage(Some(&img));
    }
    more.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    more.setToolTip(Some(&NSString::from_str("Server actions")));
    more.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
    unsafe {
        more.setTarget(Some(&*(&*target as *const StatusTarget as *const AnyObject)));
        more.setAction(Some(sel!(actMore:)));
    }
    main.addSubview(&more);

    add_sep(&main, mtm, rect(PAD, top(66.0, 1.0), inner, 1.0));

    // —— Sync band: headline + %, Pause/Resume, bar, upload/download + time left ——
    let head = label(mtm, "", rect(PAD, top(80.0, 20.0), inner - 256.0, 20.0), 14.0, true);
    main.addSubview(&head);
    // "42%" while moving; "Last sync Yesterday 23:10" when done.
    let pct = label(mtm, "", rect(W - PAD - 170.0, top(80.0, 20.0), 170.0, 20.0), 13.0, true);
    pct.setAlignment(NSTextAlignment::Right);
    main.addSubview(&pct);
    let pause_btn = button(
        mtm,
        &target,
        "Pause",
        sel!(actPause:),
        rect(W - PAD - 78.0, top(78.0, 24.0), 78.0, 24.0),
    );
    pause_btn.setControlSize(NSControlSize::Small);
    pause_btn.setHidden(true);
    main.addSubview(&pause_btn);
    let bar = NSProgressIndicator::new(mtm);
    bar.setStyle(NSProgressIndicatorStyle::Bar);
    bar.setControlSize(NSControlSize::Small);
    bar.setIndeterminate(false);
    bar.setMinValue(0.0);
    bar.setMaxValue(100.0);
    bar.setFrame(rect(PAD, top(104.0, 12.0), inner, 12.0));
    main.addSubview(&bar);
    let detail = label(mtm, "", rect(PAD, top(120.0, 16.0), inner - 120.0, 16.0), 11.0, false);
    detail.setTextColor(Some(&NSColor::secondaryLabelColor()));
    main.addSubview(&detail);
    let eta = label(mtm, "", rect(W - PAD - 120.0, top(120.0, 16.0), 120.0, 16.0), 11.0, false);
    eta.setAlignment(NSTextAlignment::Right);
    eta.setTextColor(Some(&NSColor::secondaryLabelColor()));
    main.addSubview(&eta);

    // —— Activity ——
    let caption = label(mtm, "ACTIVITY · LAST 24 HOURS", rect(PAD, top(150.0, 16.0), 200.0, 16.0), 11.0, true);
    caption.setHidden(true);
    let list_sep = NSBox::new(mtm);
    list_sep.setBoxType(NSBoxType::Separator);
    list_sep.setTitlePosition(NSTitlePosition::NoTitle);
    list_sep.setFrame(rect(PAD, top(142.0, 1.0), inner, 1.0));
    main.addSubview(&list_sep);
    main.addSubview(&caption);

    let scroll = NSScrollView::new(mtm);
    scroll.setFrame(rect(PAD, top(150.0, ACT_H), inner, ACT_H));
    scroll.setHasVerticalScroller(true);
    scroll.setHasHorizontalScroller(false);
    scroll.setAutohidesScrollers(true);
    scroll.setBorderType(NSBorderType::NoBorder);

    let table = NSTableView::new(mtm);
    table.setFrame(rect(0.0, 0.0, inner, ACT_H));
    // Room for the scroller and the cell spacing of the plain style.
    for (id, w) in [
        ("icon", 22.0),
        ("label", inner - 22.0 - TIME_W - 64.0),
        ("time", TIME_W),
    ] {
        let col = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &NSString::from_str(id));
        col.setWidth(w);
        col.setResizingMask(NSTableColumnResizingOptions::NoResizing);
        table.addTableColumn(&col);
    }
    table.setHeaderView(None);
    table.setStyle(NSTableViewStyle::Plain);
    table.setRowHeight(ROW_H);
    table.setUsesAlternatingRowBackgroundColors(false);
    table.setBackgroundColor(&NSColor::windowBackgroundColor());
    table.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::NoColumnAutoresizing);
    table.setAllowsEmptySelection(true);
    unsafe {
        table.setDataSource(Some(ProtocolObject::from_ref(&*target)));
        table.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        table.setTarget(Some(&*(&*target as *const StatusTarget as *const AnyObject)));
        table.setDoubleAction(Some(sel!(actRow:)));
    }
    // Right-click a row: show the file in Finder, or clear activity.
    let menu = NSMenu::new(mtm);
    let reveal = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str("Show in Finder"),
            Some(sel!(actReveal:)),
            &NSString::from_str(""),
        )
    };
    unsafe { reveal.setTarget(Some(&*(&*target as *const StatusTarget as *const AnyObject))) };
    menu.addItem(&reveal);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let clear = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str("Clear Activity"),
            Some(sel!(actClearActivity:)),
            &NSString::from_str(""),
        )
    };
    unsafe { clear.setTarget(Some(&*(&*target as *const StatusTarget as *const AnyObject))) };
    menu.addItem(&clear);
    unsafe { table.setMenu(Some(&menu)) };
    scroll.setDocumentView(Some(&table as &NSView));
    main.addSubview(&scroll);
    let empty = label(mtm, "No recent activity", rect(PAD, top(150.0 + ACT_H / 2.0 - 10.0, 20.0), inner, 20.0), 12.0, false);
    empty.setAlignment(NSTextAlignment::Center);
    empty.setTextColor(Some(&NSColor::tertiaryLabelColor()));
    empty.setHidden(true);
    main.addSubview(&empty);
    let guide = build_guide(mtm, &target, &root);

    // —— Settings + Footer ——
    let set_sep_y = 150.0 + ACT_H + 12.0;
    add_sep(&root, mtm, rect(PAD, top(set_sep_y, 1.0), inner, 1.0));
    let login = switch(
        mtm,
        &target,
        "Start at Login",
        sel!(actLogin:),
        rect(PAD, top(set_sep_y + 10.0, 22.0), 130.0, 22.0),
    );
    root.addSubview(&login);
    let auto_update = switch(
        mtm,
        &target,
        "Auto-update",
        sel!(actAuto:),
        rect(PAD + 140.0, top(set_sep_y + 10.0, 22.0), 120.0, 22.0),
    );
    root.addSubview(&auto_update);

    let foot_y = 14.0;
    let version = label(
        mtm,
        &format!("v{}", env!("CARGO_PKG_VERSION")),
        rect(PAD, foot_y + 4.0, 70.0, 16.0),
        11.0,
        false,
    );
    version.setTextColor(Some(&NSColor::secondaryLabelColor()));
    root.addSubview(&version);
    root.addSubview(&link_btn(
        mtm,
        &target,
        "GitHub",
        sel!(actGithub:),
        rect(PAD + 70.0, foot_y + 2.0, 52.0, 20.0),
    ));
    let update_btn = button(
        mtm,
        &target,
        "Update",
        sel!(actUpdate:),
        rect(PAD + 128.0, foot_y, 70.0, 24.0),
    );
    update_btn.setHidden(true);
    root.addSubview(&update_btn);
    root.addSubview(&link_btn(
        mtm,
        &target,
        "Rui Almeida",
        sel!(actAuthor:),
        rect(W - PAD - 88.0, foot_y + 2.0, 88.0, 20.0),
    ));

    Widgets {
        window,
        target,
        watch,
        size,
        server_icon,
        server_title,
        server_detail,
        pair,
        head,
        pct,
        pause_btn,
        bar,
        detail,
        eta,
        table,
        caption,
        scroll,
        login,
        auto_update,
        version,
        update_btn,
        more,
        change,
        folder_icon,
        folder_path: RefCell::new("\u{0}".into()),
        list_sep,
        empty,
        main,
        guide,
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect {
        origin: NSPoint { x, y },
        size: NSSize {
            width: w,
            height: h,
        },
    }
}

fn add_sep(parent: &NSView, mtm: MainThreadMarker, frame: NSRect) {
    let sep = NSBox::new(mtm);
    sep.setBoxType(NSBoxType::Separator);
    sep.setTitlePosition(NSTitlePosition::NoTitle);
    sep.setFrame(frame);
    parent.addSubview(&sep);
}

fn label(
    mtm: MainThreadMarker,
    s: &str,
    frame: NSRect,
    size: f64,
    bold: bool,
) -> Retained<NSTextField> {
    let f = NSTextField::new(mtm);
    f.setStringValue(&NSString::from_str(s));
    f.setEditable(false);
    f.setBezeled(false);
    f.setDrawsBackground(false);
    f.setSelectable(false);
    f.setFrame(frame);
    f.setAlignment(NSTextAlignment::Left);
    let font = if bold {
        NSFont::systemFontOfSize_weight(size, unsafe { objc2_app_kit::NSFontWeightSemibold })
    } else {
        NSFont::systemFontOfSize(size)
    };
    f.setFont(Some(&font));
    f.setTextColor(Some(&NSColor::labelColor()));
    f
}

fn button(
    mtm: MainThreadMarker,
    target: &StatusTarget,
    title: &str,
    action: Sel,
    frame: NSRect,
) -> Retained<NSButton> {
    let b = NSButton::new(mtm);
    b.setTitle(&NSString::from_str(title));
    b.setBezelStyle(NSBezelStyle::Push);
    b.setFrame(frame);
    unsafe {
        b.setTarget(Some(&*(target as *const StatusTarget as *const AnyObject)));
        b.setAction(Some(action));
    }
    b
}

fn link_btn(
    mtm: MainThreadMarker,
    target: &StatusTarget,
    title: &str,
    action: Sel,
    frame: NSRect,
) -> Retained<NSButton> {
    link_btn_colored(mtm, target, title, action, frame, NSColor::linkColor())
}

fn set_link_title(b: &NSButton, title: &str, color: Retained<NSColor>) {
    let font = NSFont::systemFontOfSize(12.0);
    let underline = NSNumber::numberWithInteger(NSUnderlineStyle::Single.0);
    let attrs: Retained<NSDictionary<NSString, AnyObject>> = unsafe {
        NSDictionary::from_slices(
            &[
                NSForegroundColorAttributeName,
                NSUnderlineStyleAttributeName,
                NSFontAttributeName,
            ],
            &[
                &*color as &AnyObject,
                &*underline as &AnyObject,
                &*font as &AnyObject,
            ],
        )
    };
    let attributed = unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &NSString::from_str(title),
            Some(&attrs),
        )
    };
    b.setAttributedTitle(&attributed);
}

fn link_btn_colored(
    mtm: MainThreadMarker,
    target: &StatusTarget,
    title: &str,
    action: Sel,
    frame: NSRect,
    color: Retained<NSColor>,
) -> Retained<NSButton> {
    let b = NSButton::new(mtm);
    b.setBezelStyle(NSBezelStyle::AccessoryBar);
    b.setBordered(false);
    b.setControlSize(NSControlSize::Small);
    b.setFrame(frame);
    set_link_title(&b, title, color);
    unsafe {
        b.setTarget(Some(&*(target as *const StatusTarget as *const AnyObject)));
        b.setAction(Some(action));
    }
    b
}

fn switch(
    mtm: MainThreadMarker,
    target: &StatusTarget,
    title: &str,
    action: Sel,
    frame: NSRect,
) -> Retained<NSButton> {
    let b = NSButton::new(mtm);
    b.setTitle(&NSString::from_str(title));
    b.setButtonType(NSButtonType::Switch);
    b.setControlSize(NSControlSize::Small);
    b.setFrame(frame);
    unsafe {
        b.setTarget(Some(&*(target as *const StatusTarget as *const AnyObject)));
        b.setAction(Some(action));
    }
    b
}


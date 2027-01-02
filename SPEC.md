# Backup Sync Tool — Product & Technical Spec

**Single source of truth** for the desktop apps (`backup-sync-tool`) and their contract with the Laravel control plane (`box-rui-cam`).

**Architecture: live sync** — a small self-hosted Dropbox built from a control plane (Laravel) and a file plane (S3-compatible object store). Files are stored **whole, under their real name and path** (never content-addressed/hashed chunks — the operator must be able to browse, copy, and recover files directly in the bucket). The bucket is the file index: Laravel's database holds only devices, pairing requests, and folder kinds (`folders`).

Branches: active development in `backup-sync-tool` happens on `main` (`old-main` holds the legacy WebDAV build and stays untouched; `pre-backup-folders` tags `f74de3f` / `v2026.1.8`). In `box-rui-cam`, `live-sync` deploys to production (`box.rui.cam` / `backup.rui.cam`) via Forge — never access Forge directly.

---

## Product decisions

| Decision | Choice |
| --- | --- |
| Folder kinds | **Sync folder**: full multi-device two-way live sync. **XD backup** (`mode = backup`): uploads, and receives only files uploaded on the site (see **Backup folders**) |
| Conflicts | Last-writer-wins (no `.sync-conflict` copies); overwritten versions stay in bucket history for 30 days |
| File layout | Whole files under `{bucket}/{customer}/{relative/path}` (no chunking, no hash names) |
| Control plane | One Laravel site (`https://box.rui.cam`, alias `backup.rui.cam`): QR pairing, device tokens, revoke, signing, customer file/history UI |
| Bytes host | One S3-compatible bucket (`SPACES_*` env in Laravel — DigitalOcean Spaces in prod, rclone locally). Desktop never picks vendor or holds store keys |
| Version retention | 30 days via S3 bucket versioning (`php artisan storage:versioning`) |
| Platforms | **Windows 7 SP1 x64 – Windows 11** (raw Win32 via `windows-rs`, Win7 import-audited) and **macOS 12+** (native AppKit menu bar app + `--daemon` LaunchAgent) |
| Stack rules | Blocking `ureq` HTTP; no async runtime, AWS SDK, Electron, webview, egui, nwg, Syncthing, or WebDAV |

---

## Architecture

```text
[Win/Mac app] --pair / list / move / signed URLs--> [Laravel: box.rui.cam]
       |                                                       |
       | PUT / GET / DELETE directly with signed URLs          | one S3 key: list, copy, sign, history
       v                                                       v
                     [S3 bucket: {customer}/{path}]
```

| System | Responsibility |
| --- | --- |
| Laravel | QR pairing approve/deny, device tokens, revoke, folder kind (`backup` \| `sync`), bucket listing, presigned URLs, server-side copy/move, operator file view & 30-day version restore. The DB keeps no file records, only a 7-day list of changes |
| Object store | Whole files under real paths; S3 bucket versioning keeps 30-day history |
| Desktop | Watch local folder, list bucket, 3-way compare with per-device local state, transfer changed files directly via signed URLs, report live status and 24-hour activity |

---

## Data model & sync rules

### Whole files by real name

- Object key layout: `{bucket}/{customer}/{relative/path}` (forward slashes, no leading slash, no `..`), e.g. `box.rui.cam/ruis-macbook-pro-10/Invoices/2026/inv-001.pdf`.
- Single-part PUT carries the whole file (max 5 GiB; bigger files are skipped with a log line). Single-part ETag is the file's MD5.
- Ignored paths, at any depth and with everything in them: unfinished files (`*.bst-tmp`, `*.tmp`, `*.crdownload`, `*.part`, `*.partial`, any case), Google Drive and Dropbox working folders (`.tmp.driveupload`, `.tmp.drivedownload`, `.dropbox.cache`), OS junk and lock files (`.DS_Store`, `.localized`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`, `Icon\r`, `Thumbs.db`, `desktop.ini`, `$RECYCLE.BIN`, `._*`, `~$*`, `.~lock.*`), and patterns from `.bstignore` in the watch folder root.

### Local state & three-way compare

Per path, the device remembers at last sync: object `etag`, local `size`, and local `mtime_ns` (JSON under `sync/{device_uuid}.json`, stamped with the watch folder `root` — changing the watch folder drops prior state so missing files never delete bucket objects and existing files are compared by MD5).

| Local | Bucket | Action (Sync folder) |
| --- | --- | --- |
| changed only | same | upload (skipped if MD5 == ETag — never re-upload identical bytes) |
| same | changed only | download, verify size + MD5 against ETag |
| changed | changed, or never synced | equal MD5: record without transfer. Otherwise later write wins (local mtime vs bucket LastModified). A losing local edit is uploaded first and the winner put back on top, so the edit stays in bucket history |
| deleted | unchanged | delete object |
| unchanged | deleted | delete local file |
| deleted | changed | download again |
| changed | deleted | upload again |

Folders sync like files, in sync folders only. In the bucket a folder exists when a file is under it, or when it has an entry of its own: an empty object `{path}/`, which the desktop makes for a folder without files and deletes with the folder (`sync/files` lists them as `folders`; `src/sync/folders.rs`). The device remembers the folders that were on both sides. New, renamed, emptied and deleted folders follow on every device. A folder deleted elsewhere is removed here only when nothing but OS junk is left in it. With a server that sends no `folders`, a folder goes when its last file was deleted or moved away on another device.

Transfers never hold up a change. One coordinator (`src/sync/engine.rs`) owns the state and never waits: it compares both sides, does renames, deletes and folders on this computer at once, and queues the rest (`src/sync/queue.rs`). Workers take it in separate lanes: bucket deletes and folder entries, bucket renames, copies from history, small files (32), big files (2, and 1 more for files up to 512 MB) and hashing. What is new in a plan goes before what already waited. A path with a worker is left out of every plan until its result is recorded. The list of local files (`src/sync/index.rs`) follows file-system events; the whole folder is walked at start, after lost events, and every 10 minutes. What changed after it asked for a listing wins over that listing. Before a delete in the bucket the file is looked up on disk again, and a local file that changed since the last sync is never deleted.

An empty listing after a non-empty sync never deletes local files; they upload again. Every approved device may create, edit, rename, and delete (no `can_delete_files`). Files added to the bucket manually sync to every device.

### Backup folders (`mode = "backup"`)

The folder's name decides its kind: `xdpt-<number>…` is a backup folder, any other name is a sync folder.

| Case | Sync folder | Backup folder |
| --- | --- | --- |
| New or changed local file | upload (newer wins) | upload; local copy always wins |
| File in bucket only | download | noted in state, not downloaded |
| File uploaded on the site | download | downloaded once per upload, also over an unchanged local file; a new or edited local file wins |
| Deleted locally | deleted from bucket | stays in bucket |
| Gone from bucket, still local | deleted locally | uploads again |

Site uploads: Laravel writes a marker `_sent/{customer}/{path}` whose content is the file's ETag. `sync/files` returns `sent` (the marker's time) while the marker matches the file; the desktop stores the last `sent` it received per path, so a file deleted locally does not come back until it is uploaded on the site again.

Laravel also enforces this: `sync/sign` refuses `DELETE` with `422` (not `401`/`403`), and `sync/move` with `from` copies without deleting the old key.

### Server-side moves & history reuse

- **Local rename/move**: a new local path matching the size and MD5/ETag of a path deleted from the bucket in the same round uses `POST /api/sync/move` (`from` → `to`, ≤100 files / ≤1 GiB per call) instead of re-uploading bytes.
- **File came back**: a new local file ≥256 KiB with no bucket object asks `sync/move` without `from` to copy any stored version (current or 30-day history) matching its MD5. `Not found.` falls back to normal upload and is cached until restart.
- **Remote rename/move**: a new bucket path whose ETag + size match an unchanged local file is renamed (if old path left bucket) or copied locally (temp + rename) without downloading bytes.

---

## Configuration & secrets

The desktop is paired when config has non-empty `device_token_enc`, `device_uuid`, and `customer`.

```json
{
  "watch_folder": "C:\\XDSoftware\\backups",
  "pair_api_base": "https://box.rui.cam",
  "device_token_enc": "DPAPI-or-keychain-handle",
  "device_uuid": "desktop-uuid",
  "customer": "xdpt-59655-palmeira-minimercado",
  "server_approved_at": "1784050000",
  "start_with_windows": true,
  "auto_update": true,
  "sync_paused": false
}
```

| State | Windows | macOS |
| --- | --- | --- |
| Config | `%LOCALAPPDATA%\BackupSyncTool\backupsynctool.json` (migrates old exe-adjacent file once) | `~/Library/Application Support/BackupSyncTool/backupsynctool.json` |
| Local sync DB | `%LOCALAPPDATA%\BackupSyncTool\sync\` | `~/Library/Application Support/BackupSyncTool/sync/` |
| Logs (always on, 30 days) | `%LOCALAPPDATA%\BackupSyncTool\logs\` | `~/Library/Application Support/BackupSyncTool/logs/` |
| 24 h activity | `%LOCALAPPDATA%\BackupSyncTool\activity.log` | `~/Library/Application Support/BackupSyncTool/activity.log` |

- Nothing is written beside the executable.
- Secrets: Windows DPAPI (`src/secret.rs`, entropy `webdavsync-v1`); macOS Keychain (`cam.rui.backupsynctool`, `security … -A` so ad-hoc rebuilds never prompt). Never log device tokens or signed URLs.

---

## Pairing, disconnect & control plane contract

### Pairing (`POST /api/pair/start`, `GET /api/pair/status/{poll_token}`)

`POST /api/pair/start` sends `machine_name` (required), `windows_user`, `app_version`, and untrusted display hints (`detected_install_path`, `detected_backup_path`, `xd_license_number`, `xd_customer_name`, `suggested_customer`). XD detection is Windows-only and applies only while `watch_folder` is the XD default path.

Response includes `code`, `approve_url` (QR target), `poll_token`, `poll_interval_ms`, and optional `control_plane_url` (`APP_URL`, no trailing slash — desktop logs `control_plane_url mismatch` if it differs from `pair_api_base`).

Approval returns once via poll: `status: "approved"`, `device_uuid`, `device_token`, `customer` (no store keys). Both Windows and macOS use the shared cancellable flow and status mapper in `src/pairing.rs`. Desktop validates all fields, stages and protects the token, atomically saves config, and starts sync. Failed, cancelled, or rejected pairing must never replace an active pairing. When a new pairing replaces an old one, the desktop revokes the old one (`POST /api/sync/disconnect`), also when the destination folder changed.

**First-run flow** (same on both OSes): while not paired, the window and the QR panel lead the user through two steps — choose the folder to back up, then scan the QR code (`src/setup_guide.rs` holds the shared words). The QR code opens on its own, with no extra click, when:
- a folder is chosen while not paired (from the guide, **Choose…**, or a missing-folder link), or
- the app is opened interactively, not paired, with a valid `watch_folder` already set (on Windows this includes the XD Software backups folder found on first launch). Never on a `--background` start.
Cancelling or closing the QR panel never reopens it until the user asks again.

Default `pair_api_base` = `https://box.rui.cam` (editable + persisted: Windows via **Change Server** in the pairing window; macOS via tray **Advanced → Control plane URL…** or **Change Server…** in the pairing panel).

### Disconnect

Disconnecting from the desktop confirms with the user, stops the sync engine, atomically clears `device_token_enc`, `device_uuid`, `customer`, `server_approved_at`, and `sync_paused`, removes the macOS Keychain handle and `sync/{device_uuid}.json`, and resets UI state to disconnected. It also revokes the device on Laravel (`POST /api/sync/disconnect`) in the background; being offline never blocks Disconnect, but the computer then stays listed until an operator removes it. Local files, bucket files, `watch_folder`, `pair_api_base`, `start_with_windows`, and `auto_update` are kept.

---

## Sync protocol & performance

Authenticated with `Authorization: Bearer <device_token>` (`throttle:sync`, 600 req/min per device — not per IP, for Cloudflare Tunnel). Only `401` means the pairing ended (visible reconnect state); every other error, `403` included, is shown and retried without clearing credentials.

| Endpoint | Contract |
| --- | --- |
| `GET /api/sync/files?app_version=` | `{files:[{path,size,etag,modified}], mode: "backup"\|"sync", cursor}` (missing `mode` = `sync`; missing `cursor` = a server without a list of changes). `app_version` goes only in the first listing that works after the engine starts, so the site knows the version after an update |
| `GET /api/sync/changes?since=` | `{cursor, reset, old_apps, changes:[{number,path,file,url}]}`: what changed in the bucket after `since` |
| `POST /api/sync/changed` | `{paths}` → `{numbers}`: this device changed these paths; the server looks in the bucket and writes down what is there |
| `POST /api/sync/sign` | `{method: GET\|PUT\|DELETE, paths:[…]}` (1..500) → `{urls, expires_in}` (1 h SigV4 `UNSIGNED-PAYLOAD`) |
| `POST /api/sync/move` | `{moves:[{from?,to,etag}]}` (1..100) → `{results:[{etag}\|{error}]}` |
| `POST /api/sync/disconnect` | Revokes the calling device |

Engine behavior:
1. Starts on launch (if paired and not paused), after pair approval, and after saving a watch folder.
2. The FS watcher names the changed paths; they are read after 0.08 s of quiet (0.3 s when one is gone, for programs that save by replacing the file) and planned at once. The device asks the server for changes about three times a second in sync folders, once a second when nothing changed for 5 minutes, and every 10 s in backup folders, and reports its own right after the bucket has them. Each change has a number: one that is older than the listing, or than what this device did to that path itself, is skipped. What was not reported yet is saved and reported after a restart. The whole bucket is listed at start, on `reset`, and every 15 minutes; with `old_apps`, or a server without a list of changes, every 4 s in sync folders and 60 s in backup folders (slower when the listing itself is slow: three times its length, 120 s at most). Pause, Disconnect and a folder change stop the engine without blocking the window; the next engine starts once the stopped one has ended.
3. URLs are signed in batches of ≤200 files just before use. Parallel workers: **32** for small files, **2** (+1 up to 512 MB) for files from 32 MB (each download uses ranged parallel GET), **4** for streaming MD5; the activity list shows the percent of each moving file and keeps those rows on top.
4. Downloads stream to `.{name}.bst-tmp`, verify size + MD5, then atomically rename; files modified mid-transfer are compared again and retried. A folder that can't be read is shown and skipped, and nothing in it counts as deleted.
5. Small memory: the target is 10 MB on both systems, whatever the number of files. Measured with 42,903 files (v2.0.14): Windows 9 to 12 MB; macOS about 23 MB in the background and 33 to 37 MB with the window open (an empty AppKit menu bar app already takes about 11 MB). To keep it small: one 48-byte record per file with names packed per folder (`src/sync/table.rs`), the listing and the saved state read and written as a stream, freed memory given back after big work, and workers that start when needed and end after 20 s idle. Measure it on both systems before a release that touches sync.

---

## Desktop UI requirements (Windows & macOS parity)

**Strict feature parity**: Windows and macOS must always have the **exact same user-facing features** — only native UI chrome (Win32 vs AppKit) and OS-specific plumbing (DPAPI vs Keychain, `HKCU\...\Run` vs LaunchAgent, and Windows-only XD Software auto-detection) may differ. Never add a feature to only one OS or remove a control/checkbox from one OS without matching the other.

- **Main window** (on Windows resizable in both directions, not below the size the layout needs):
  - Header showing watch folder (clickable to open in Explorer/Finder — or folder picker when missing/unset — folder file count + total size `1,234 files · 2.3 GB`, and Change/Choose action; stale nonexistent paths are never shown) and server status (destination name, connected/connecting/offline/missing-folder/reconnect state, kept accessible even if the watch folder is missing). Same few controls on both: one **Change…** (**Choose…** when unset) for the folder, and the server actions: **Reconnect** and **Disconnect** buttons on Windows; on macOS a `⋯` menu with **Reconnect Server…** and **Disconnect…**, plus a **Reconnect Server** button while the link is down.
  - **Sync band**: one clean line while idle (`All synced` + `Last sync HH:MM`, **never** "100%" or a bar when done; `Watch folder not found` / `Offline, retrying…` / `Paused` when not synced); progress bar, percentage, upload/download byte split & speed (files the server copies inside the bucket show as `Copying in the cloud`, not as an upload), and ETA while active or comparing hashes; **Pause / Resume** button on the right whenever paired.
  - **Setup guide** (while not paired): fills the window above the footer in place of the header, sync band and activity list; the window shrinks to fit it. Keep it to a few words — no explanatory sentences. App icon + **Set up backup**, then two numbered steps (tick when done), each with its own button under it:
    - **1 Choose a folder** — **Choose Folder…** (primary). Once set: ticked, the path under the title, and **Change Folder…** (secondary; still offered while pairing). On Windows, when the folder is the XD Software backups folder, the title reads **XD Software folder found**.
    - **2 Scan the QR code** — **Show QR Code** (primary) once a folder is set; `Waiting for approval…` under the title while a request is open, and the button then brings the open QR panel to the front instead of starting a new request.
    - The QR panel is titled **Connect this computer** with the heading **Scan with your phone to connect**.
  - **Activity list** (once paired): last 24 hours, newest first, one row per file with latest state, direction arrow (`↑`/`↓`/`→`), or for a delete a grey `×` and `{name} deleted` in grey, and sync timestamp (`HH:MM` / `Yesterday HH:MM`); files still moving when sync stops (Pause) leave the list; auto-clears on Disconnect (leaving just `Disconnected from <name>.`) and on watch-folder change (diagnostic `logs/` stay untouched); double-click opens file (or nearest existing parent folder), right-click reveals in Explorer/Finder or runs **Clear Activity**.
  - **Footer**: **Start with Windows** / **Start at Login** and **Auto-update** checkboxes in the bottom bar on both Windows and macOS, followed by version, GitHub link, **Update** button (shown when a newer release exists), and author link.
- **Tray / menu bar**:
  - Closing main window hides to tray/menu bar; clicking/double-clicking tray icon reopens it.
  - Live icon and tooltip reflecting idle / syncing / paused / offline / reconnect-required / last sync time.
  - **Pause / Resume Sync** (persisted in `sync_paused`).
  - **Disconnect** (when paired): Windows main window **Disconnect** button, or tray menu **Disconnect…**; macOS main window `⋯` menu → **Disconnect…**, or tray menu **Advanced → Disconnect Server…**.
  - **macOS tray menu** (right-click): aligned grid with header (app icon + status + pause/play toggle), clickable folder row, last 10 finished files (click reveals in Finder), **Advanced** submenu (`Start at Login`, `Auto-update`, `Control plane URL…`, `Open Logs`, `Finder Icons…`, `Disconnect Server…`), and `Quit`.
  - **Finder icons** (macOS only; Explorer shows only the first ~15 overlay handlers, so Windows has none): the Finder Sync extension `FinderIcons.appex` marks items in the watch folder as synced (green) or waiting (blue); skipped items get no mark. The engine writes what is not synced to `finder/status.json` in the app support folder, the only file the sandboxed extension may read outside the watch folder. An item changed or added after the last check shows as waiting, so the marks stay true while the app is closed. macOS keeps the extension off until the user allows it: **Advanced → Finder Icons…** opens that settings page.
- **Auto-start & Auto-update**:
  - `start_with_windows` defaults to `true` and is synced to the OS on launch and on toggle (Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\BackupSyncTool` with `--background`; macOS: `~/Library/LaunchAgents/cam.rui.backupsynctool.plist` with `--background`).
  - `auto_update` defaults to `true`: checks GitHub latest release on launch, downloads and replaces the desktop bundle automatically when enabled, or shows the **Update** button when disabled. An update installed while the app is hidden restarts it hidden. The download must match the SHA-256 GitHub publishes for it; macOS also checks the bundle's signing team.
  - Routine notices go to activity + `logs/` (never blocking MessageBoxes for routine notices; confirmation dialogs only for destructive/restart actions like Disconnect or Update).

---

## Build, test & release

Three scripts only (never launch from `target/debug` or `target/release`):

| Script | Contract |
| --- | --- |
| `./build-macos.sh` | Builds the app and its `FinderIcons.appex` (needs `swiftc`), signs, copies `Backup Sync Tool.app` to `dist/macos/` and repo root, launches unless `--no-launch` (`--package`, `--install`, `--notarize`, `--identity=…`) |
| `.\build-windows.ps1` | Builds `x86_64-win7-windows-msvc`, runs `dumpbin` Win7 import audit, copies `backupsynctool.exe` to repo root and `dist\windows\` (+ zip), launches unless `-NoLaunch` |
| `./release.sh [version]` | Bumps the version (plain `2.0.1`, no year; numbers up to `2026.1.18` count as older), builds Win7 bundle on the Windows host (`ra668xps17`), builds + notarizes macOS app, tags `vX.Y.Z`, uploads **both** platforms to one GitHub release marked **Latest** (never pre-release) |

- **Two-device e2e**: `./dev/e2e/two-device-sync.sh` (local rclone + Laravel on scratch SQLite, or `E2E_API=https://box.rui.cam` against prod) tests `two_device_sync_e2e` and `backup_folder_e2e`.
- **Operator smoke** (Win7, current Windows, macOS): verify control plane URL matches `APP_URL`, pair, test two-way creates/edits/renames/offline edits/deletes/last-writer-wins (loser in 30-day history), backup-folder behavior (uploads; site uploads come down once), disconnect & re-pair, device revoke (`401`), and Laravel customer file/history view.

---

## Storage choice & out of scope

- **Storage choice (2026-09-28)**: DigitalOcean Spaces (`$5/mo` incl. 250 GiB + 1 TB egress, one shared bucket `box.rui.cam` avoids bucket/key limits); Backblaze B2 (~`$6.95/TB`) or self-hosted Garage/ZFS are env-only swaps. Hetzner Object Storage (100-bucket cap, 64 KB min object, throttling) and proxying bytes through Laravel/Cloudflare were rejected.
- **Out of scope**: WebDAV / shared folder passwords, Syncthing / Proxmox CT 105, Filestash, conflict-copy UX, per-device deletion permissions, desktop storage-vendor picker. Old WebDAV data migration is a one-off script (`box-rui-cam/scripts/webdav-to-spaces.sh`).

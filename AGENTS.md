# Agent Instructions

- **Spec**: [SPEC.md](SPEC.md) is the single source of truth for product requirements, sync protocol, UI behavior, and operator smoke. **Do not add more markdown** — update `SPEC.md`. Leave `license-inspector/` alone.
- **Branches**: Work on `main`. `old-main` is the legacy WebDAV build — do not touch it.
- **Never access Forge** (no tokens, deploy, or production `.env`). Operator owns Laravel live env/deploy.
- **Windows machine**: available via Rex (`rex -S xps`) / SSH (`ra668xps17`) at `C:\Users\rui.almeida\code\backup-sync-tool`.

## Build, Launch & Release

After **every** code change that affects the running app, rebuild (never launch from `target/debug` or `target/release`). Confirm 0 errors and process running (or staged with no-launch).

| Script | Use |
| --- | --- |
| `./build-macos.sh` | Mac: build + sign + copy `Backup Sync Tool.app` to root & `dist/macos/` + launch (`--no-launch` / `--package` / `--install` / `--notarize`) |
| `.\build-windows.ps1` | Windows: Win7-audited build + copy `backupsynctool.exe` to root & `dist\windows\` + launch (`-NoLaunch` to skip run) |
| `./release.sh` | Mac: releases BOTH — bump → remote Windows build → notarized Mac package → tag → GitHub Latest |

Not on every WIP commit/push, **but once a change to the tool is validated (compiled, tested, and verified working on macOS and Windows), commit, push, and run `./release.sh` to ship a new `vX.Y.Z` release**. `./release.sh` always ships Windows and Mac together in one GitHub release, marked **Latest**, never pre-release. Do not force-move tags unless repairing.

## Hard Constraints

- **Feature parity**: Windows and macOS must ship the **exact same features** (only native chrome, OS storage/startup plumbing, and Windows-only XD detection differ). Never add or drop a user-facing control/checkbox on only one platform.
- Rust app in repo root; Windows UI is raw Win32 (`windows-rs`, Win7 SP1 x64 required); macOS is native AppKit. No egui, nwg, webview, Electron, async runtime, AWS SDK, Syncthing, or WebDAV.
- Blocking `ureq` HTTP only.
- Config lives in `%LOCALAPPDATA%\BackupSyncTool\backupsynctool.json` (Windows) / `~/Library/Application Support/BackupSyncTool/backupsynctool.json` (macOS). Never write beside the exe.
- Secrets: Windows DPAPI (`webdavsync-v1`), macOS Keychain (`security … -A`). Never log device tokens or signed URLs.
- Whole files under `{bucket}/{customer}/{path}`, last-writer-wins (no `.sync-conflict` copies), 30-day bucket versioning, no `can_delete_files`.
- Use `notify_user()` / `notify_user_status()` for routine notices — no MessageBox except explicit destructive/restart confirmations (Disconnect, Update).

## Win32 Gotchas

- `WM_DRAWITEM` only for direct children of parent.
- Preallocate `WM_CTLCOLORSTATIC` brushes in `WndState`.
- `SS_CENTERIMAGE` (`0x0200`) is `SS_REALSIZEIMAGE` — center text manually.
- BGR: `#2B4FA3` → `COLORREF(0x00A34F2B)`.
- `Config::Default` must be explicit.
- `ureq` v2: `.into_string()` + `serde_json::from_str()`.

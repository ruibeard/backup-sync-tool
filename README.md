# Backup Sync Tool

Native Windows (7–11) and macOS (12+) clients for a self-hosted Dropbox / backup monitor (`box.rui.cam`): live two-way sync and upload-only XD backup folders, QR pairing, per-device tokens, server-side moves, and 30-day bucket version history.

Product & technical spec: [SPEC.md](SPEC.md).

## Build & release

```bash
./build-macos.sh              # build, sign, copy to root, launch
./release.sh                  # bump + build Windows (remote) + notarized Mac + GitHub Latest
```

```powershell
.\build-windows.ps1           # Win7-audited build, copy to root + dist\windows\, launch
.\build-windows.ps1 -NoLaunch
```

Two-device end-to-end sync test (needs `rclone`, `php`, `jq`, and `../box-rui-cam`):

```bash
./dev/e2e/two-device-sync.sh
```

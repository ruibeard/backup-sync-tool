#!/usr/bin/env bash
# macOS: release .app (in-process file sync engine) -> dist/macos/
# Flags: --install --no-launch --package --identity=X --notarize
# --notarize: Developer ID identity + hardened runtime, then notarytool + staple.
#   Needs a stored profile: xcrun notarytool store-credentials "$NOTARY_PROFILE" (default: notary)
set -euo pipefail
cd "$(dirname "$0")"

VER="$(awk -F'"' '/^version = /{print $2; exit}' Cargo.toml)"
OUT=dist/macos
APP="$OUT/Backup Sync Tool.app"
ID=cam.rui.backupsynctool
INSTALL=0 LAUNCH=1 PACKAGE=0 NOTARIZE=0
NOTARY_PROFILE="${NOTARY_PROFILE:-notary}"
SIGN="${MACOS_SIGN_IDENTITY:--}"

for a in "$@"; do
  case "$a" in
    --install|-i) INSTALL=1 ;;
    --no-launch) LAUNCH=0 ;;
    --package|-p) PACKAGE=1; LAUNCH=0 ;;
    --identity=*) SIGN="${a#--identity=}" ;;
    --notarize) NOTARIZE=1 ;;
  esac
done

if [[ $NOTARIZE -eq 1 && "$SIGN" == "-" ]]; then
  SIGN="$(security find-identity -v -p codesigning | awk -F'"' '/Developer ID Application/{print $2; exit}')"
  [[ -n "$SIGN" ]] || { echo "error: --notarize needs a Developer ID Application identity" >&2; exit 1; }
fi

mkdir -p "$OUT"

# Preserve logs created beside the executable by older, unsealed builds before
# replacing the app bundle. Current builds write to Application Support.
LEGACY_LOGS="$APP/Contents/MacOS/logs"
STATE_LOGS="$HOME/Library/Application Support/BackupSyncTool/logs"
if [[ -d "$LEGACY_LOGS" ]]; then
  mkdir -p "$STATE_LOGS"
  cp -p "$LEGACY_LOGS"/*.log "$STATE_LOGS"/ 2>/dev/null || true
fi

cargo build --release
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp -f target/release/backupsynctool "$OUT/backupsynctool"
cp -f "$OUT/backupsynctool" "$APP/Contents/MacOS/backupsynctool"
chmod +x "$OUT/backupsynctool" "$APP/Contents/MacOS/backupsynctool"
[[ -f assets/AppIcon.icns ]] && cp -f assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Backup Sync Tool</string>
  <key>CFBundleDisplayName</key><string>Backup Sync Tool</string>
  <key>CFBundleIdentifier</key><string>$ID</string>
  <key>CFBundleVersion</key><string>$VER</string>
  <key>CFBundleShortVersionString</key><string>$VER</string>
  <key>CFBundleExecutable</key><string>backupsynctool</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
EOF

# Finder icons: a sandboxed extension that reads one status file and nothing else.
FINDER="$APP/Contents/PlugIns/FinderIcons.appex"
mkdir -p "$FINDER/Contents/MacOS"
xcrun swiftc -O -parse-as-library -application-extension -module-name FinderIcons \
  -target "$(uname -m)-apple-macos12.0" -framework FinderSync \
  -Xlinker -e -Xlinker _NSExtensionMain \
  src/macos/finder/FinderIcons.swift -o "$FINDER/Contents/MacOS/FinderIcons"
sed -e "s/@ID@/$ID/" -e "s/@VER@/$VER/" src/macos/finder/Info.plist > "$FINDER/Contents/Info.plist"

xattr -cr "$APP" 2>/dev/null || true
if [[ $NOTARIZE -eq 1 ]]; then
  SIGN_ARGS=(--options runtime --timestamp)
else
  SIGN_ARGS=(--timestamp=none)
fi
codesign --force --sign "$SIGN" "${SIGN_ARGS[@]}" --entitlements src/macos/finder/entitlements.plist "$FINDER"
codesign --force --sign "$SIGN" "${SIGN_ARGS[@]}" "$APP/Contents/MacOS/backupsynctool"
codesign --force --sign "$SIGN" --identifier "$ID" "${SIGN_ARGS[@]}" "$APP"
codesign --verify --strict --verbose=2 "$APP"

if [[ $NOTARIZE -eq 1 ]]; then
  ZIP="$OUT/notarize.zip"
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"
  xcrun notarytool submit "$ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
  rm -f "$ZIP"
  xcrun stapler staple "$APP"
  spctl --assess --type execute --verbose=2 "$APP"
fi

# Repo-root copy, like backupsynctool.exe on Windows; launch from here.
rm -rf "Backup Sync Tool.app"
ditto "$APP" "Backup Sync Tool.app"
LAUNCH_APP="$(pwd)/Backup Sync Tool.app"
if [[ $PACKAGE -eq 1 ]]; then
  arch=$(uname -m); [[ $arch == arm64 ]] && arch=aarch64
  tar -C "$OUT" -czf "$OUT/backupsynctool-macos-${arch}.tar.gz" \
    "Backup Sync Tool.app"
fi
if [[ $INSTALL -eq 1 ]]; then
  rm -rf "/Applications/Backup Sync Tool.app"
  ditto "$APP" "/Applications/Backup Sync Tool.app"
  LAUNCH_APP="/Applications/Backup Sync Tool.app"
fi
if [[ $LAUNCH -eq 1 ]]; then
  pkill -x backupsynctool 2>/dev/null || true
  rm -f "$HOME/Library/Application Support/BackupSyncTool/backupsynctool.pid"
  open "$LAUNCH_APP"
  sleep 1
  pgrep -x backupsynctool >/dev/null || { echo "error: app did not start" >&2; exit 1; }
fi
echo "ok $LAUNCH_APP"

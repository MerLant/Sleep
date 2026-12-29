#!/bin/sh
# Builds dist/Sleep.app. macOS grants microphone and screen access to an app
# bundle; a bare binary borrows the permissions of the terminal it runs in.
# Extra arguments go to cargo, e.g. `scripts/bundle-macos.sh --features aec`.
set -eu
cd "$(dirname "$0")/.."
cargo build --release -p sleep-desktop "$@"
app=dist/Sleep.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp target/release/sleep-desktop "$app/Contents/MacOS/"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>sleep-desktop</string>
  <key>CFBundleIdentifier</key><string>app.sleep.desktop</string>
  <key>CFBundleName</key><string>Sleep</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>CFBundleDocumentTypes</key><array><dict>
    <key>CFBundleTypeName</key><string>Плагин Sleep</string>
    <key>CFBundleTypeRole</key><string>Viewer</string>
    <key>LSHandlerRank</key><string>Owner</string>
    <key>LSItemContentTypes</key><array><string>app.sleep.plugin</string></array>
  </dict></array>
  <key>UTExportedTypeDeclarations</key><array><dict>
    <key>UTTypeIdentifier</key><string>app.sleep.plugin</string>
    <key>UTTypeDescription</key><string>Плагин Sleep</string>
    <key>UTTypeConformsTo</key><array><string>public.data</string></array>
    <key>UTTypeTagSpecification</key><dict>
      <key>public.filename-extension</key><array><string>sleepplugin</string></array>
    </dict>
  </dict></array>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Микрофон нужен для разговора в голосовых каналах.</string>
</dict></plist>
PLIST
codesign --force --sign - "$app"
echo "$app"

#!/bin/bash
# Test installer of the light client for macOS:
#   macos.sh VERSION SOURCE OUTPUT
# SOURCE holds TonoLite, tono-lite-helper and tono-lite-core. The result has
# only the ad-hoc signature Apple silicon asks for and is not notarized. It
# shares no file, launch daemon or interface name with the released app.
set -euo pipefail
version=$1 source=$2 output=$3
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
id=com.raydocs.tono.lite

root="$work/root"
folder="$root/Applications/Tono Lite"
app="$folder/Tono Lite.app/Contents"
tools="$root/Library/PrivilegedHelperTools/$id"
mkdir -p "$app/MacOS" "$app/Resources" "$tools"
install -m 755 "$source/TonoLite" "$app/MacOS/"
install -m 755 "$source/tono-lite-helper" "$source/tono-lite-core" "$tools/"
install -m 755 "$here/uninstall.command" "$folder/Uninstall Tono Lite.command"
install -m 644 "$here/../../windows/app/src-tauri/icons/icon.icns" "$app/Resources/TonoLite.icns"
cat > "$app/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$id</string>
    <key>CFBundleName</key><string>Tono Lite</string>
    <key>CFBundleExecutable</key><string>TonoLite</string>
    <key>CFBundleIconFile</key><string>TonoLite</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>LSUIElement</key><true/>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$tools/tono-lite-helper" "$tools/tono-lite-core" "$folder/Tono Lite.app"

# Install where we say, not over a copy found elsewhere.
pkgbuild --analyze --root "$root" "$work/components.plist" > /dev/null
plutil -replace 0.BundleIsRelocatable -bool NO "$work/components.plist"
pkgbuild --root "$root" --component-plist "$work/components.plist" --scripts "$here/macos-scripts" \
  --identifier "$id" --version "$version" --install-location / "$work/lite.pkg" > /dev/null
cat > "$work/distribution.xml" <<XML
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>Tono Lite ${version}（测试版）</title>
    <options customize="never" require-scripts="false" hostArchitectures="arm64"/>
    <domains enable_localSystem="true" enable_currentUserHome="false" enable_anywhere="false"/>
    <volume-check><allowed-os-versions><os-version min="14.0"/></allowed-os-versions></volume-check>
    <choices-outline><line choice="default"/></choices-outline>
    <choice id="default"><pkg-ref id="$id"/></choice>
    <pkg-ref id="$id" version="$version">lite.pkg</pkg-ref>
</installer-gui-script>
XML
mkdir -p "$output"
productbuild --distribution "$work/distribution.xml" --package-path "$work" \
  "$output/TonoLite-test-$version.pkg" > /dev/null

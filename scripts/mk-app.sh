#!/bin/sh
# Build Portal.app: the SwiftUI front end (gui/) with the portal command
# inside it. Result: target/Portal.app. Ad-hoc signed, for this Mac.
set -e
cd "$(dirname "$0")/.."
# The version: PORTAL_VERSION (a release sets it from its tag), else Cargo's.
version="${PORTAL_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
build="${PORTAL_BUILD:-1}"
cargo build --release
# A rebuilt binary has lost its signature, and cannot start VMs without it.
codesign --force --sign - --entitlements portal.entitlements target/release/portal
# SwiftUI in the Command Line Tools' newer SDKs needs compiler plugins that
# only Xcode has: use Xcode's tools for the app when it is there.
xcode=/Applications/Xcode.app/Contents/Developer
# PORTAL_STRICT=1 (as in CI) fails the build on any Swift warning.
strict="${PORTAL_STRICT:+-Xswiftc -warnings-as-errors}"
if [ -z "$DEVELOPER_DIR" ] && [ -d "$xcode" ]; then
  (cd gui && DEVELOPER_DIR="$xcode" swift build -c release $strict)
else
  (cd gui && swift build -c release $strict)
fi
app=target/Portal.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers" "$app/Contents/Resources"
cp gui/.build/release/PortalApp "$app/Contents/MacOS/Portal"
# The icon, exported from gui/Resources/portal-icon.svg by scripts/mk-icon.sh.
cp gui/Resources/Portal.icns "$app/Contents/Resources/Portal.icns"
cp target/release/portal "$app/Contents/Helpers/portal"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Portal</string>
  <key>CFBundleDisplayName</key><string>Portal</string>
  <key>CFBundleIdentifier</key><string>dev.portal.app</string>
  <key>CFBundleExecutable</key><string>Portal</string>
  <key>CFBundleIconFile</key><string>Portal</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version%%-*}</string>
  <key>CFBundleVersion</key><string>$build</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
</dict>
</plist>
PLIST
# The helper creates VMs, so it carries the virtualization entitlement.
codesign --force --sign - --entitlements portal.entitlements "$app/Contents/Helpers/portal"
codesign --force --sign - "$app"
du -sh "$app"

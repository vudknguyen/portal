#!/bin/sh
# Export the app icon (gui/Resources/portal-icon.svg) at every size macOS
# asks for and pack them into gui/Resources/Portal.icns, which mk-app.sh
# puts in the app. Run after changing the drawing; needs rsvg-convert
# (brew install librsvg). The .icns is kept in the repository, so building
# the app does not need it.
set -e
cd "$(dirname "$0")/.."
svg=gui/Resources/portal-icon.svg
set_dir=$(mktemp -d)/Portal.iconset
mkdir -p "$set_dir" gui/Resources
for size in 16 32 128 256 512; do
  rsvg-convert -w $size -h $size "$svg" -o "$set_dir/icon_${size}x${size}.png"
  rsvg-convert -w $((size * 2)) -h $((size * 2)) "$svg" -o "$set_dir/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$set_dir" -o gui/Resources/Portal.icns
ls -l gui/Resources/Portal.icns

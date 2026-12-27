#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
export MACOSX_DEPLOYMENT_TARGET=12.0
host=$(rustc -vV | sed -n 's/^host: //p')
case "$host" in *-apple-darwin) ;; *) echo "Use a Mac with Xcode Command Line Tools"; exit 1 ;; esac
target=${1:-$host}
case "$target" in
  aarch64-apple-darwin) arch=arm64 ;;
  x86_64-apple-darwin) arch=x86_64 ;;
  *) echo "Unsupported macOS target"; exit 1 ;;
esac
if [ "$host" = "$target" ]; then
  cargo build --release --locked
  binary=target/release/vsem-winrar
else
  cargo build --release --locked --target "$target"
  binary="target/$target/release/vsem-winrar"
fi
lipo "$binary" -verify_arch "$arch"
# File providers may add FinderInfo to a .app in a synchronised project.
# Sign a clean bundle outside the project and package it before copying it back.
stage=$(mktemp -d "${TMPDIR:-/tmp}/vsem-macos.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
app="$stage/VSEM WinRAR.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp -X "$binary" "$app/Contents/MacOS/vsem-winrar"
mkdir -p dist "$stage/AppIcon.iconset"
for px in 16 32 128 256; do
  sips -z "$px" "$px" assets/app.png --out "$stage/AppIcon.iconset/icon_${px}x${px}.png" >/dev/null
  if [ "$px" -lt 256 ]; then
    sips -z "$((px*2))" "$((px*2))" assets/app.png --out "$stage/AppIcon.iconset/icon_${px}x${px}@2x.png" >/dev/null
  fi
done
iconutil -c icns "$stage/AppIcon.iconset" -o "$app/Contents/Resources/AppIcon.icns"
version=$(cargo metadata --no-deps --locked --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["packages"][0]["version"])')
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>VSEM WinRAR</string>
<key>CFBundleIdentifier</key><string>io.github.vsemvamdam.vsemwinrar</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleExecutable</key><string>vsem-winrar</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>CFBundleVersion</key><string>3</string>
<key>CFBundleDevelopmentRegion</key><string>ru</string>
<key>CFBundleLocalizations</key><array><string>ru</string></array>
<key>LSMinimumSystemVersion</key><string>12.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>CFBundleIconFile</key><string>AppIcon</string>
</dict></plist>
PLIST
plutil -lint "$app/Contents/Info.plist"
cp -X LICENSE README.md "$app/Contents/Resources/"
python3 scripts/notices.py "$target" > "$app/Contents/Resources/NOTICE.txt"
codesign --force --sign - "$app"
codesign --verify --strict "$app"
suffix=""
if [ "$host" != "$target" ]; then suffix="-cross"; fi
zipfile="dist/VSEM-WinRAR-${target}${suffix}.zip"
ditto -c -k --norsrc --keepParent "$app" "$zipfile"
ditto -x -k "$zipfile" "$stage/check"
codesign --verify --strict "$stage/check/VSEM WinRAR.app"
if [ -n "${GITHUB_ACTIONS:-}" ]; then
  python3 scripts/manifest.py "$zipfile" "$target"
fi
ditto --norsrc "$app" "dist/VSEM WinRAR.app"

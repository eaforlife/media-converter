#!/usr/bin/env bash
set -euo pipefail

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
arch="$1"
platform="$(uname -s)"
out="$(pwd)/out/native-release"

if [[ "$platform" == Darwin ]]; then
  binary="${2:-target/release/ea-media-tools}"
  mac_arch="$arch"
  if [[ "$arch" == x64 ]]; then
    mac_arch=x86_64
  fi
  xcrun lipo "$binary" -verify_arch "$mac_arch"
  app="$out/stage-$arch/EA Media Tools.app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$out/macos-$arch"
  cp "$binary" "$app/Contents/MacOS/ea-media-tools"
  cp config.ini presets.ini LICENSE THIRD_PARTY_NOTICES.md "$app/Contents/Resources/"
  cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>io.github.eaforlife.ea-media-tools</string>
  <key>CFBundleName</key><string>EA Media Tools</string>
  <key>CFBundleExecutable</key><string>ea-media-tools</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
  ditto -c -k --keepParent "$app" "$out/macos-$arch/EA-Media-Tools-$version-darwin-$arch.zip"
else
  stage="$out/stage-$arch"
  mkdir -p "$stage/DEBIAN" "$stage/usr/bin" "$stage/usr/share/ea-media-tools" "$stage/usr/share/applications" "$out/debian-$arch"
  install -m 755 target/release/ea-media-tools "$stage/usr/bin/ea-media-tools"
  install -m 644 config.ini presets.ini LICENSE THIRD_PARTY_NOTICES.md "$stage/usr/share/ea-media-tools/"
  cat > "$stage/DEBIAN/control" <<CONTROL
Package: ea-media-tools
Version: $version
Section: video
Priority: optional
Architecture: $arch
Maintainer: EA Media Tools <ea.0691@gmail.com>
Depends: libc6, libgl1, libxkbcommon0, libxcb1, xdg-desktop-portal, tar, xz-utils
Description: Desktop video and audio converter
CONTROL
  cat > "$stage/usr/share/applications/ea-media-tools.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=EA Media Tools
Exec=ea-media-tools
Categories=AudioVideo;Video;
Terminal=false
DESKTOP
  dpkg-deb --root-owner-group --build "$stage" "$out/debian-$arch/ea-media-tools_$version-$arch.deb"
fi

#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(target/release/nt-bridge version)
dmg="dist/nt-bridge-v${version#nt-bridge }-macos-universal.dmg"
work=$(mktemp -d target/dmg.XXXXXX)
mkdir -p "$work/image" dist
ditto "target/release/NT Bridge.app" "$work/image/NT Bridge.app"
ln -s /Applications "$work/image/Applications"
cp LICENSE README.md "$work/image/"
hdiutil create -ov -format UDZO -fs HFS+ -volname "NT Bridge" -srcfolder "$work/image" "$dmg"
hdiutil verify "$dmg"
hdiutil attach -readonly -nobrowse -mountpoint "$work/volume" "$dmg"
trap 'hdiutil detach "$work/volume"' EXIT
codesign --verify --deep --strict "$work/volume/NT Bridge.app"
[[ $(readlink "$work/volume/Applications") == /Applications ]]
[[ $("$work/volume/NT Bridge.app/Contents/MacOS/nt-bridge" version) == "$version" ]]

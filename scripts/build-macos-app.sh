#!/usr/bin/env bash
# Wrap the existing release CLI, matching its architectures and version.
set -euo pipefail
cd "$(dirname "$0")/.."
cli=target/release/nt-bridge
version=$("$cli" version)
version=${version#nt-bridge }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
work=$(mktemp -d target/menu-bar.XXXXXX)
trap 'rm -rf "$work"' EXIT
contents="$work/NT Bridge.app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources" "$work/Bridge.iconset"
swift macos/Icon.swift "$work/Bridge.iconset"
iconutil -c icns "$work/Bridge.iconset" -o "$contents/Resources/Bridge.icns"
sed "s/VERSION/$version/g" macos/Info.plist > "$contents/Info.plist"
plutil -lint "$contents/Info.plist"
cp "$cli" "$contents/MacOS/nt-bridge"
codesign --force --sign - "$contents/MacOS/nt-bridge"

slices=()
for arch in $(lipo -archs "$cli"); do
    swiftc -swift-version 6 -O -warnings-as-errors -target "$arch-apple-macos13.0" \
        macos/Bridge.swift macos/AppDelegate.swift macos/main.swift -o "$work/$arch"
    slices+=("$work/$arch")
done
lipo -create "${slices[@]}" -output "$contents/MacOS/NT Bridge"
codesign --force --sign - "$work/NT Bridge.app"
codesign --verify --deep --strict "$work/NT Bridge.app"

swiftc -swift-version 6 -warnings-as-errors -target "$(uname -m)-apple-macos13.0" \
    macos/Bridge.swift macos/AppDelegate.swift macos/BridgeTests.swift -o "$work/test"
env -u NT_BRIDGE_TOKEN "$work/test" "$contents/MacOS/nt-bridge"

rm -rf "target/release/NT Bridge.app"
mv "$work/NT Bridge.app" target/release/

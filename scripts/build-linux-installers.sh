#!/usr/bin/env bash
# Build for Ubuntu 24.04 x86-64, using the existing release executable.
set -euo pipefail
cd "$(dirname "$0")/.."
cli=${1:-target/release/nt-bridge}
version=$("$cli" version)
version=${version#nt-bridge }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
base="dist/nt-bridge-v$version-linux-x86_64"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root="$work/nt-bridge"
mkdir -p dist "$root/usr/bin" "$root/DEBIAN"
install -m755 "$cli" "$root/usr/bin/nt-bridge"
# shellcheck disable=SC2046
gcc -O2 -Wall -Werror desktop/linux/tray.c -o "$root/usr/bin/nt-bridge-tray" \
    $(pkg-config --cflags --libs gtk+-3.0 json-glib-1.0 ayatana-appindicator3-0.1)
desktop-file-validate desktop/linux/nt-bridge.desktop
install -Dm644 desktop/linux/nt-bridge.desktop "$root/usr/share/applications/nt-bridge.desktop"
install -Dm644 desktop/nt-bridge.png "$root/usr/share/icons/hicolor/256x256/apps/nt-bridge.png"
install -Dm644 README.md "$root/usr/share/doc/nt-bridge/README.md"
install -Dm644 LICENSE "$root/usr/share/doc/nt-bridge/copyright"
cat > "$root/DEBIAN/control" <<EOF
Package: nt-bridge
Version: $version
Architecture: amd64
Maintainer: No Such Device <thorinside@users.noreply.github.com>
Section: sound
Priority: optional
Depends: libc6 (>= 2.38), libasound2t64 | libasound2, libgtk-3-0t64 | libgtk-3-0, libglib2.0-0t64 | libglib2.0-0, libayatana-appindicator3-1, libjson-glib-1.0-0
Description: Desktop controls and MIDI bridge for the Expert Sleepers disting NT
Homepage: https://github.com/No-Such-Device/nt-bridge
EOF
dpkg-deb --root-owner-group --build "$root" "$base.deb"
dpkg-deb --extract "$base.deb" "$work/extracted"

# Keep the desktop's GTK, GLib and ALSA. Bundle the less common tray and JSON libraries.
image="$work/AppDir"
mkdir -p "$image/usr/lib"
cp -a "$root/usr/." "$image/usr/"
cp desktop/linux/{AppRun,nt-bridge.desktop} desktop/nt-bridge.png "$image/"
install -Dm644 desktop/linux/runtime.LICENSE "$image/usr/share/doc/type2-runtime/copyright"
ln -s nt-bridge.png "$image/.DirIcon"
for pkg in libayatana-appindicator3-1 libayatana-indicator3-7 libayatana-ido3-0.4-0 \
           libdbusmenu-gtk3-4 libdbusmenu-glib4 libjson-glib-1.0-0; do
    dpkg-query -L "$pkg" | grep -E '/lib[^/]+\.so\.[0-9]+$' | while read -r lib; do
        cp -L "$lib" "$image/usr/lib/"
    done
    install -Dm644 "/usr/share/doc/$pkg/copyright" "$image/usr/share/doc/$pkg/copyright"
done

# Type 2 AppImages are a runtime followed by the application filesystem.
curl --fail --location --retry 3 -o "$work/runtime" \
    https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
echo "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d  $work/runtime" | sha256sum -c -
mksquashfs "$image" "$work/filesystem" -root-owned -noappend -comp gzip -no-progress
cat "$work/runtime" "$work/filesystem" > "$base.AppImage"
chmod +x "$base.AppImage"

export NO_AT_BRIDGE=1 RUST_LOG=error APPIMAGE_EXTRACT_AND_RUN=1
for program in "$work/extracted/usr/bin/nt-bridge-tray" "$base.AppImage"; do
    echo "Testing Connect and Disconnect with $program"
    timeout 45 dbus-run-session -- xvfb-run -a "$program" --smoke-test
done

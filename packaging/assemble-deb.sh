#!/bin/sh
# Runs inside the build container; see build-deb.sh.
set -eu
name=com.segar.gdrivesync
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
pkg=$(mktemp -d)
chmod 755 "$pkg"
id=com.segar.gdrivesync
for bin in gdrive gdrived gdrivectl; do
    install -Dm755 "target-docker/release/$bin" "$pkg/usr/bin/$bin"
done
install -Dm644 data/gdrived.service "$pkg/usr/lib/systemd/user/gdrived.service"
install -Dm644 data/$id.Daemon.service "$pkg/usr/share/dbus-1/services/$id.Daemon.service"
install -Dm644 data/$id.desktop "$pkg/usr/share/applications/$id.desktop"
install -Dm644 data/$id.metainfo.xml "$pkg/usr/share/metainfo/$id.metainfo.xml"
for icon in data/icons/*.svg; do
    install -Dm644 "$icon" "$pkg/usr/share/icons/hicolor/scalable/apps/$(basename "$icon")"
done
install -Dm644 docs/SETUP.md "$pkg/usr/share/doc/$name/SETUP.md"
printf 'Copyright: Chandirasegaran\nLicense: MIT OR Apache-2.0\n' > "$pkg/usr/share/doc/$name/copyright"

# With a client here, users only ever see "Continue with Google".
if [ -f data/client.json ]; then
    install -Dm644 data/client.json "$pkg/usr/share/$name/client.json"
fi

# Library dependencies, worked out from the binaries.
work=$(mktemp -d)
mkdir "$work/debian"
printf 'Source: com.segar.gdrivesync\nPackage: com.segar.gdrivesync\nArchitecture: amd64\n' > "$work/debian/control"
depends=$(cd "$work" && dpkg-shlibdeps -O "$pkg"/usr/bin/* 2>/dev/null | sed 's/^shlibs:Depends=//')
[ -n "$depends" ]

mkdir "$pkg/DEBIAN"
cat > "$pkg/DEBIAN/control" <<CONTROL
Package: $name
Version: $version
Architecture: amd64
Maintainer: Chandirasegaran <noreply@localhost>
Installed-Size: $(du -ks "$pkg/usr" | cut -f1)
Depends: $depends
Recommends: gnome-keyring | kwalletmanager | keepassxc, gnome-shell-extension-appindicator
Section: net
Priority: optional
Description: Back up and sync folders with Google Drive
 Real-time backup or two-way sync of chosen folders, with gitignore-style
 exclusions, a tray icon and a command line tool.
CONTROL
mkdir -p dist
dpkg-deb --root-owner-group --build "$pkg" "dist/${name}_${version}_amd64.deb"

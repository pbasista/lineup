#!/bin/sh
set -eu
[ "$#" -eq 3 ] || { echo 'Usage: build.sh LINEUP-BINARY aarch64|armv7|x86_64 OUTPUT.deb' >&2; exit 2; }
case "$2" in
    aarch64) arch=arm64 ;;
    armv7) arch=armhf ;;
    x86_64) arch=amd64 ;;
    *) echo 'Unvalidated architecture.' >&2; exit 2 ;;
esac
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/../../Cargo.toml")
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
chmod 0755 "$stage"
sh "$here/../stage.sh" "$1" "$stage"
mkdir -m 0755 "$stage/DEBIAN"
cat > "$stage/DEBIAN/control" <<EOF
Package: lineup
Version: $version
Section: video
Priority: optional
Architecture: $arch
Maintainer: LineUp contributors
Depends: ca-certificates, ffmpeg (>= 7:6.1), fonts-dejavu-core, libc6, libgcc-s1, mpv, systemd, init-system-helpers
Homepage: https://github.com/pbasista/lineup
Description: shared Linux media player for a trusted LAN
 Embedded browser controller and supervised mpv playback, with a persistent
 queue, playlists, and a space-limited local replay cache.
EOF
for script in postinst prerm postrm; do
    install -m755 "$here/$script" "$stage/DEBIAN/$script"
done
dpkg-deb --root-owner-group --build "$stage" "$3"

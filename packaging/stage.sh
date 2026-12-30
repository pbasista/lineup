#!/bin/sh
# Stage the shared installation tree without touching the live system.
set -eu
[ "$#" -eq 2 ] || { echo 'Usage: stage.sh LINEUP-BINARY DESTDIR' >&2; exit 2; }
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=$1
[ -n "$2" ] || { echo 'Supply a staging directory.' >&2; exit 2; }
dest=$(realpath -m -- "$2")
[ -x "$binary" ] && [ -f "$binary" ] || { echo 'Supply an executable LineUp release binary.' >&2; exit 1; }
[ -n "$dest" ] && [ "$dest" != / ] || { echo 'Supply a staging directory.' >&2; exit 2; }
install -Dm755 "$binary" "$dest/usr/bin/lineup"
for unit in lineup.service lineup-update.service lineup-update.timer; do
    install -Dm644 "$root/packaging/systemd/$unit" "$dest/usr/lib/systemd/system/$unit"
done
install -Dm644 "$root/packaging/systemd/lineup-desktop.service" "$dest/usr/lib/systemd/user/lineup-desktop.service"
install -Dm644 "$root/packaging/systemd/lineup.sysusers" "$dest/usr/lib/sysusers.d/lineup.conf"
install -Dm644 "$root/packaging/systemd/70-lineup-cec.rules" "$dest/usr/lib/udev/rules.d/70-lineup-cec.rules"
install -Dm644 "$root/packaging/systemd/lineup.dnssd" "$dest/usr/share/lineup/lineup.dnssd"
install -Dm644 "$root/web/lineup.svg" "$dest/usr/share/lineup/lineup.svg"
install -Dm644 "$root/README.md" "$dest/usr/share/doc/lineup/README.md"
install -Dm644 "$root/GUIDE.md" "$dest/usr/share/doc/lineup/GUIDE.md"
install -Dm644 "$root/ANDROID.md" "$dest/usr/share/doc/lineup/ANDROID.md"
for image in controller.png tv-video.jpg android-video.png tv.jpg android.png; do
    install -Dm644 "$root/screenshots/$image" "$dest/usr/share/doc/lineup/screenshots/$image"
done
install -Dm644 "$root/CHANGELOG.md" "$dest/usr/share/doc/lineup/CHANGELOG.md"
install -Dm644 "$root/LICENSE" "$dest/usr/share/doc/lineup/LICENSE"
install -Dm644 "$root/packaging/copyright" "$dest/usr/share/doc/lineup/copyright"
install -Dm644 "$root/src/player/fonts/LICENSE" "$dest/usr/share/doc/lineup/dejavu-font-license.txt"
install -Dm644 "$root/src/player/fonts/NotoEmoji-LICENSE" "$dest/usr/share/doc/lineup/noto-emoji-font-license.txt"
install -Dm644 "$root/web/vendor/NOTICE.txt" "$dest/usr/share/doc/lineup/web-notice.txt"

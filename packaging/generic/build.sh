#!/bin/sh
set -eu
[ "$#" -eq 3 ] || [ "$#" -eq 4 ] || { echo 'Usage: build.sh LINEUP-BINARY aarch64|armv7|x86_64 OUTPUT.tar.gz [NOTICES-DIR]' >&2; exit 2; }
case "$2" in aarch64|armv7|x86_64) ;; *) echo 'Unvalidated architecture.' >&2; exit 2 ;; esac
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/../../Cargo.toml")
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
name=lineup-$version-linux-$2
sh "$here/../stage.sh" "$1" "$stage/$name"
if [ "$#" -eq 4 ]; then
    install -m644 "$4"/* "$stage/$name/usr/share/doc/lineup/"
fi
install -m755 "$here/install.sh" "$stage/$name/install.sh"
printf '%s\n' "$2" > "$stage/$name/architecture"
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@${SOURCE_DATE_EPOCH:-0}" -C "$stage" -cf "$stage/payload.tar" "$name"
gzip -n -c "$stage/payload.tar" > "$3"

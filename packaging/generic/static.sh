#!/bin/sh
# Run from a checkout with cargo-zigbuild, ziglang and the Rust target installed.
set -eu
export LC_ALL=C
cd "$(dirname "$0")/../.."
case "${1:-}" in
    x86_64) target=x86_64-unknown-linux-musl; machine='Advanced Micro Devices X86-64'; emulator=qemu-x86_64 ;;
    aarch64) target=aarch64-unknown-linux-musl; machine=AArch64; emulator=qemu-aarch64 ;;
    armv7) target=armv7-unknown-linux-musleabihf; machine=ARM; emulator=qemu-arm ;;
    *) echo 'Usage: static.sh x86_64|aarch64|armv7' >&2; exit 2 ;;
esac
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
name=lineup-$version-linux-$1
out=${CARGO_TARGET_DIR:-target}
binary=$out/$target/release/lineup
# Zig supplies the C cross-compiler for SQLite and ring. Keep rust-lld
# for Rust's bundled musl CRT and linker flags (including the A53 erratum).
linker="CARGO_TARGET_$(printf '%s' "$target" | tr 'a-z-' 'A-Z_')_LINKER"
env "$linker=rust-lld" cargo zigbuild --release --locked --target "$target"

# A successful cross-link alone does not guarantee a standalone executable.
header=$(readelf -hW "$binary")
printf '%s\n' "$header" | grep -Eq "Machine: +$machine$"
if [ "$1" = armv7 ]; then printf '%s\n' "$header" | grep -q 'hard-float ABI'; fi
elf=$(readelf -lWd "$binary")
if printf '%s\n' "$elf" | grep -Eq 'INTERP|\(NEEDED\)'; then
    echo "Expected a static executable: $binary" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p "$out/dist" "$work/notices"
python3 packaging/generic/notices.py "$target" "$work/notices"
sh packaging/generic/build.sh "$binary" "$1" "$out/dist/$name.tar.gz" "$work/notices"
tar -xzf "$out/dist/$name.tar.gz" -C "$work"
status=0
"$work/$name/install.sh" --destdir "$work/root" --lan 192.168.1.20 || status=$?
[ "$status" -eq 2 ] || { echo 'Expected a usage error when mixing staging and LAN install.' >&2; exit 1; }
"$work/$name/install.sh" --destdir "$work/root"
installed=$work/root/usr/bin/lineup
cmp "$binary" "$installed"
case "$(uname -m):$1" in
    aarch64:aarch64|x86_64:x86_64|armv7l:armv7|armv8l:armv7) actual=$("$installed" --version) ;;
    *) actual=$("$emulator" "$installed" --version) ;;
esac
[ "$actual" = "lineup $version" ] || { echo "Unexpected version: $actual" >&2; exit 1; }
cd "$out/dist"
sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
sha256sum -c "$name.tar.gz.sha256"

#!/usr/bin/env bash
# Exercise the installer against an actual native release archive, without root.
set -euo pipefail
cd "$(dirname "$0")/../.."
source ./install.sh
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export HOME="$work/home with spaces"
mkdir -p "$HOME"

expect_failure() {
    if ("$@") >"$work/error" 2>&1; then die "Unexpected success: $*"; fi
}

[[ $(package_family archarm arch) == pacman ]]
[[ $(package_family raspbian debian) == apt-get ]]
[[ $(package_family ubuntu debian) == apt-get ]]
[[ $(package_family fedora '') == dnf ]]
[[ $(userspace_arch x86_64 64 '') == x86_64 ]]
[[ $(userspace_arch aarch64 64 '') == aarch64 ]]
[[ $(userspace_arch aarch64 64 armhf) == armv7 ]]
[[ $(userspace_arch aarch64 32 '') == armv7 ]]
[[ $(userspace_arch armv7l 32 armhf) == armv7 ]]
[[ $(userspace_arch armv6l 32 armhf) != armv7 ]]
[[ $(userspace_arch riscv64 64 '') == native ]]
expect_failure bash install.sh --dry-run --lan 192.168.11.256
expect_failure bash install.sh --dry-run --local --lan 192.168.1.1
expect_failure bash install.sh --dry-run --lan 203.0.113.1
expect_failure bash install.sh --dry-run --destdir /

# Use the release checksum in the presence of unrelated archives. Reject an
# absent or duplicated record and data changed after creating the manifest.
detect_system
detect_arch
archive="lineup-$version-linux-$arch.tar.gz"
cp -- "$1" "$work/$archive"
sums=$work/SHA256SUMS
(cd "$work" && sha256sum "$archive") > "$work/correct"
sed 's/\.tar\.gz$/-other.tar.gz/' "$work/correct" > "$sums"
expect_failure verify_release
cat "$work/correct" >> "$sums"
verify_release
lan=192.168.1.20
command_line=$(install_personal)
[[ $command_line == *"--listen $lan:8080"* ]]
[[ $("$HOME/.local/bin/lineup" --version) == "lineup $version" ]]
[[ ! -e $HOME/.config/systemd ]]
arch=native
status=0
get_release || status=$?
[[ $status == 44 ]]
detect_arch
cat "$work/correct" >> "$sums"
expect_failure verify_release
cp "$work/correct" "$sums"
printf 'unexpected content' >> "$work/$archive"
expect_failure verify_release
grep -q 'SHA-256 verification failed' "$work/error"

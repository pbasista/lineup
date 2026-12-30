#!/usr/bin/env bash
# Check Pi detection and release staging without pacman, root or network access.
set -euo pipefail
cd "$(dirname "$0")/../.."
source ./install.sh
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
export HOME="$scratch/home with spaces" XDG_CACHE_HOME="$scratch/cache"

expect_failure() {
    if "$@"; then die "Unexpected success: $*"; fi
}

compatible=$scratch/compatible
printf 'raspberrypi,3-model-b\0brcm,bcm2837\0' > "$compatible"
pi_board_supported aarch64 archarm "$compatible"
expect_failure pi_board_supported armv7 archarm "$compatible"
expect_failure pi_board_supported aarch64 debian "$compatible"
printf 'raspberrypi,model-zero-2-w\0brcm,bcm2837\0' > "$compatible"
expect_failure pi_board_supported aarch64 archarm "$compatible"
printf 'raspberrypi,3-model-b-plus\0brcm,bcm2837x\0' > "$compatible"
expect_failure pi_board_supported aarch64 archarm "$compatible"

owner=linux-aarch64 header_owner=linux-aarch64-headers
release=7.3.10-1-aarch64-ARCH
kernel_version=7.3.10-1
header_version= player_arch=aarch64 player_name=mpv-drm-yu12 player_version=0.42.0-15
pacman() {
    case "$*" in
        '-Qqo -- '*/modules.builtin) printf '%s\n' "$owner" ;;
        '-Qqo -- '*/build/Makefile) printf '%s\n' "$header_owner" ;;
        '-Q -- linux-aarch64') printf 'linux-aarch64 %s\n' "$kernel_version" ;;
        '-Q -- linux-aarch64-headers')
            [[ -n $header_version ]] && printf 'linux-aarch64-headers %s\n' "$header_version" ;;
        '-Sp --print-format %n %v -- linux-aarch64-headers='*)
            printf 'linux-aarch64-headers %s\n' "$sync_header_version" ;;
        '-Qq -- glibc') printf 'glibc\n' ;;
        '-Qip -- '*) printf 'Name          : %s\nVersion       : %s\nArchitecture  : %s\n' \
            "$player_name" "$player_version" "$player_arch" ;;
        '-Up --needed --print-format %n %v -- '*) printf '%s %s\n' "$player_name" "$player_version" ;;
        '-Qq -- '*) return 1 ;;
        *) die "Unexpected pacman request: $*" ;;
    esac
}
modinfo() { [[ ${indexed_module:-} == "${*: -1}" ]]; }
dkms() { printf '%s' "${registered_module:-}"; }

modules=$scratch/modules/$release
build=$modules/build
mkdir -p "$modules"
touch "$modules/modules.builtin"
[[ $(pi_stock_version "$modules") == "$kernel_version" ]]
owner=linux-rpi expect_failure pi_stock_version "$modules"
expect_failure pi_stock_version "$scratch/modules/not-running"

sync_header_version=$kernel_version pi_headers_ready "$modules" "$release" "$kernel_version"
sync_header_version=7.4-1 expect_failure pi_headers_ready "$modules" "$release" "$kernel_version"
ln -s "$scratch/missing" "$build"
sync_header_version=$kernel_version expect_failure pi_headers_ready "$modules" "$release" "$kernel_version"
unlink "$build"
mkdir -p "$build/include/config"
for file in Makefile .config Module.symvers; do printf 'fixture\n' > "$build/$file"; done
printf '%s\n' "$release" > "$build/include/config/kernel.release"
header_version=$kernel_version pi_headers_ready "$modules" "$release" "$kernel_version"
header_version=$kernel_version header_owner=linux-rpi-headers expect_failure pi_headers_ready "$modules" "$release" "$kernel_version"
header_version=7.4-1 expect_failure pi_headers_ready "$modules" "$release" "$kernel_version"
printf '7.4-1-aarch64-ARCH\n' > "$build/include/config/kernel.release"
header_version=$kernel_version expect_failure pi_headers_ready "$modules" "$release" "$kernel_version"

sys=$scratch/sys
bus=$sys/bus/vchiq-bus/devices
supplier=$sys/bus/platform/drivers/bcm2835_vchiq
mkdir -p "$bus" "$supplier" "$sys/devices/vchiq/bcm2835-audio" "$sys/class/video4linux/video10"
ln -s "$sys/devices/vchiq/bcm2835-audio" "$bus/bcm2835-audio"
expect_failure pi_vchiq_ready "$sys"
ln -s "$supplier" "$sys/devices/vchiq/driver"
pi_vchiq_ready "$sys"
printf 'bcm2835-isp\n' > "$sys/class/video4linux/video10/name"
expect_failure pi_decoder_conflict "$sys" "$release"
indexed_module=bcm2835_codec pi_decoder_conflict "$sys" "$release"
mkdir "$bus/vcsm-cma"
pi_decoder_conflict "$sys" "$release"
rmdir "$bus/vcsm-cma"
printf 'bcm2835-codec-decode\n' > "$sys/class/video4linux/video10/name"
pi_decoder_conflict "$sys" "$release"

root=$scratch/root
mkdir -p "$root/usr/src" "$root/etc/systemd/system"
expect_failure pi_local_decoder_setup "$root"
registered_module='bcm2835-codec-external/0.8: added' pi_local_decoder_setup "$root"
mkdir "$root/usr/src/bcm2835-codec-external-0.8"
pi_local_decoder_setup "$root"
rmdir "$root/usr/src/bcm2835-codec-external-0.8"
ln -s /dev/null "$root/etc/systemd/system/bcm2835-codec.service"
pi_local_decoder_setup "$root"

assets=$scratch/assets
mkdir "$assets"
name="mpv-drm-yu12-$player_version-aarch64.pkg.tar.zst"
file=$assets/$name
manifest=$assets/SHA256SUMS
printf 'opaque package fixture\n' > "$file"
(cd "$assets" && sha256sum "$name") > "$scratch/correct"
sed 's/  mpv-/  other-/' "$scratch/correct" > "$manifest"
expect_failure pi_verify_package "$file" "$manifest" "$player_name" "$player_version"
cat "$scratch/correct" >> "$manifest"
pi_verify_package "$file" "$manifest" "$player_name" "$player_version"
player_arch=armv7h expect_failure pi_verify_package "$file" "$manifest" mpv-drm-yu12 "$player_version"
player_version=0.42.0-14 expect_failure pi_verify_package "$file" "$manifest" "$player_name" 0.42.0-15
player_name=mpv expect_failure pi_verify_package "$file" "$manifest" mpv-drm-yu12 "$player_version"
cat "$scratch/correct" >> "$manifest"
expect_failure pi_verify_package "$file" "$manifest" "$player_name" "$player_version"
cp "$scratch/correct" "$manifest"

plan="$player_name $player_version"
pi_additive_plan "$plan" "$player_name" "$player_version" ''
expect_failure pi_additive_plan "$plan" bcm2835-codec-dkms 1.0-1 "$kernel_version"
expect_failure pi_additive_plan "$plan"$'\nglibc 9-1' "$player_name" "$player_version" ''
expect_failure pi_additive_plan $'bcm2835-codec-dkms 1.0-1\nlinux-aarch64-headers 7.4-1' bcm2835-codec-dkms 1.0-1 "$kernel_version"

download_status() {
    local asset=${1##*/}
    [[ $1 == "https://github.com/pbasista/mpv-drm-yu12/releases/download/v0.42.0-15/$asset" ]] || return 1
    if [[ ${missing_asset:-} == "$asset" ]]; then printf 404; return; fi
    cp -- "$assets/$asset" "$2" && printf 200
}
as_root() { printf '%s\n' "$@" > "$scratch/transaction"; }
work=$(mktemp -d "$scratch/download.XXXXXX")
pi_install_package "$player_name" v0.42.0-15
[[ $(<"$scratch/transaction") == $'/usr/bin/pacman\n-U\n--needed\n--noconfirm\n--\n'"$work/$player_name/$name" ]]
rm "$scratch/transaction"
work=$(mktemp -d "$scratch/download.XXXXXX")
missing_asset=$name expect_failure pi_install_package "$player_name" v0.42.0-15
[[ ! -e $scratch/transaction ]]
printf 'tampered\n' >> "$file"
work=$(mktemp -d "$scratch/download.XXXXXX")
expect_failure pi_install_package "$player_name" v0.42.0-15
[[ ! -e $scratch/transaction ]]

# Verify an older payload and unattended auto never reach package setup.
mkdir -p "$scratch/old/usr/bin"
printf '#!/bin/sh\necho "Usage: lineup [--listen ADDRESS]"\n' > "$scratch/old/usr/bin/lineup"
chmod +x "$scratch/old/usr/bin/lineup"
(
    pi_board_supported() { return 0; }
    pi_stock_version() { printf '%s\n' '7.3.10-1'; }
    pacman() { die 'Optional package queries should not run.'; }
    arch=aarch64 distro=archarm manager=pacman dry_run=0 payload=$scratch/old
    pi_mode=auto pi_acceleration </dev/null 2> "$scratch/unattended"
    grep -q 'without a terminal' "$scratch/unattended"
    pi_mode=yes pi_acceleration 2> "$scratch/old-log"
    grep -q -- '--source with a current checkout' "$scratch/old-log"
)

# A staging run takes the normal payload-install route, without package changes.
(
    detect_system() { distro=archarm; manager=pacman; }
    detect_arch() { arch=aarch64; arm32=0; }
    install_dependencies() { die 'Staging must not install runtime dependencies.'; }
    as_root() { die 'Staging must not elevate.'; }
    pi_acceleration() { die 'Staging must not offer acceleration.'; }
    get_release() {
        payload=$work/payload
        sh packaging/stage.sh "$scratch/old/usr/bin/lineup" "$payload"
        install -m755 packaging/generic/install.sh "$payload/install.sh"
    }
    main --destdir "$scratch/staged" --pi-acceleration yes
)
[[ -x $scratch/staged/usr/bin/lineup && -f $scratch/staged/usr/lib/systemd/system/lineup.service ]]
(
    install_dependencies() { :; }
    pi_acceleration() { die 'Non-service modes must not offer acceleration.'; }
    main --dry-run --manual --pi-acceleration yes
    main --dry-run --dependencies-only --pi-acceleration yes
)
expect_failure bash ./install.sh --dry-run --pi-acceleration maybe

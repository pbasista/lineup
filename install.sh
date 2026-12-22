#!/usr/bin/env bash
# Download, verify and install LineUp on a dedicated Linux player.
set -euo pipefail
export LC_ALL=C
export PATH="$PATH:/usr/sbin:/sbin"
version=0.1.0

info() { printf '%s\n' "$*" >&2; }
die() { info "LineUp: $*"; exit 1; }
usage() {
    cat <<'HELP'
Usage: bash install.sh [--dry-run] [--source DIR] [--lan IP | --local] [--manual]
       bash install.sh [--dry-run] --dependencies-only
       bash install.sh [--dry-run] [--source DIR] --destdir DIR

By default, install required packages, use the matching GitHub release or
build from source, and start the system service. Without systemd, install
for the current user instead, without automatic startup.
  --lan IP             Use this computer's private IPv4 address on a trusted LAN.
  --local              Skip the LAN prompt. Keep existing settings or use localhost.
  --manual             Install in ~/.local/bin without enabling a service.
  --source DIR         Build from a trusted local LineUp checkout instead.
  --dependencies-only  Install runtime requirements only, e.g. for a desktop.
  --destdir DIR        Stage files without sudo, package changes or service startup.
  --dry-run            Print the plan without changing files or downloading anything.
HELP
}

as_root() {
    if ((dry_run)); then
        info "Would run: ${elevate:-sudo} $*"
    else
        "$elevate" -- "$@"
    fi
}

# A missing release is different from a broken connection or server failure.
fetch() {
    local status
    status=$(curl -q --proto '=https' --tlsv1.2 --location --silent --show-error \
        --connect-timeout 15 --retry 2 --output "$2" --write-out '%{http_code}' "$1") ||
        die "Could not download $1. Check your internet connection and CA certificates."
    case $status in
        200) ;;
        404) return 44 ;;
        *) die "Download failed (HTTP $status): $1" ;;
    esac
}

# package_family ID ID_LIKE: print the package manager family, or return 1.
package_family() {
    local id likes
    read -r -a likes <<< "$2"
    for id in "$1" "${likes[@]}"; do
        case "$id" in
            debian|ubuntu|raspbian) echo apt-get; return ;;
            arch|archarm|archlinuxarm) echo pacman; return ;;
            fedora) echo dnf; return ;;
        esac
    done
    return 1
}
has_tools() { local tool; for tool; do command -v "$tool" >/dev/null || return 1; done; }
detect_system() {
    local ID= ID_LIKE= release=/etc/os-release
    [[ -r $release ]] || release=/usr/lib/os-release
    if [[ -r $release ]]; then . "$release"; fi
    distro=${ID:-unknown}
    manager=$(package_family "$distro" "$ID_LIKE") || manager=unknown
    if [[ $manager == unknown ]]; then
        for manager in apt-get dnf pacman unknown; do has_tools "$manager" && break; done
    fi
    has_tools "$manager" || { [[ $manager == dnf ]] && has_tools dnf5; } || manager=unknown
    [[ $manager != unknown ]] || info "No supported package manager on $distro; system dependencies won't be installed automatically."
}
# userspace_arch KERNEL LONG_BIT DPKG_ARCH: print the release architecture or native;
# arm32 means native ARM32 (no compatible release asset).
userspace_arch() {
    local kernel=$1 bits=$2
    case "${3:-}" in
        amd64) [[ $kernel == x86_64 ]] && echo x86_64 || echo native; return ;;
        arm64) [[ $kernel == aarch64 || $kernel == arm64 ]] && echo aarch64 || echo native; return ;;
        armhf) bits=32 ;;
        armel) echo arm32; return ;;
        ?*) echo native; return ;;
    esac
    case "$kernel:$bits" in
        x86_64:64) echo x86_64 ;;
        aarch64:64|arm64:64) echo aarch64 ;;
        aarch64:32|arm64:32|armv7l:32|armv8l:32) echo armv7 ;;
        arm*:32) echo arm32 ;;
        *) echo native ;;
    esac
}
detect_arch() {
    local kernel bits= abi=
    kernel=$(uname -m) || die 'Cannot determine Linux machine architecture.'
    if [[ $manager == apt-get ]]; then abi=$(dpkg --print-architecture 2>/dev/null) || abi=; fi
    if [[ -z $abi ]]; then bits=$(getconf LONG_BIT 2>/dev/null) || bits=; fi
    if [[ -z $abi && -z $bits ]]; then
        # ELF class of this shell, not the kernel, on systems without getconf.
        case $(od -An -tu1 -j4 -N1 /proc/$$/exe 2>/dev/null) in
            *1) bits=32 ;;
            *2) bits=64 ;;
        esac
    fi
    arch=$(userspace_arch "$kernel" "$bits" "$abi")
    arm32=0
    case "$arch" in armv7) arm32=1 ;; arm32) arm32=1; arch=native ;; esac
}
apt_refresh() {
    if [[ -z ${apt_update_status:-} ]]; then
        apt_update_status=0
        as_root apt-get update || { apt_update_status=$?; info 'Could not refresh APT package metadata.'; }
    fi
    return "$apt_update_status"
}
install_packages() {
    (( $# )) || return 0
    local dnf_cmd=dnf
    case "$manager" in
        apt-get) apt_refresh && as_root apt-get install -y --no-remove --no-install-recommends "$@" ;;
        dnf) has_tools dnf || dnf_cmd=dnf5; as_root "$dnf_cmd" install -y "$@" ;;
        pacman)
            if (( ! dry_run )) && [[ -n $(pacman -Qu || :) ]]; then
                info 'Complete a full system update (pacman -Syu) before installing dependencies.'
                return 1
            fi
            as_root pacman -S --needed --noconfirm "$@" ;;
    esac
}
version_at_least() {
    [[ $1 =~ ^$2([0-9]+)\.([0-9]+) ]] &&
        (( 10#${BASH_REMATCH[1]} > $3 || (10#${BASH_REMATCH[1]} == $3 && 10#${BASH_REMATCH[2]} >= $4) ))
}
tool_at_least() {
    local reported
    reported=$("$1" "$2" 2>/dev/null) && version_at_least "$reported" "$3" "$4" "$5"
}
apt_has_version() {
    [[ $manager == apt-get && $dry_run == 0 ]] || return 0
    local candidate
    apt_refresh && candidate=$(apt-cache policy "$1" | awk '$1 == "Candidate:" {print $2}') &&
        version_at_least "${candidate#*:}" '' "$2" "$3"
}
media_ok() {
    tool_at_least ffmpeg -version 'ffmpeg version n?' 6 1 &&
        tool_at_least ffprobe -version 'ffprobe version n?' 6 1
}
python_ok() { PATH=/usr/bin:/bin python3 -I -c 'import ssl, sys; sys.exit(sys.version_info < (3, 11))' >/dev/null 2>&1; }
js_ok() {
    local PATH=/usr/bin:/bin:/usr/local/bin
    tool_at_least deno --version 'deno ' 2 3 || tool_at_least node --version v 22 0
}
optional_arm_tool() {
    "$2" && return 0
    if [[ $manager != unknown ]] && apt_has_version "$1" "$3" "$4" && install_packages "$1"; then
        if (( dry_run )) || "$2"; then return 0; fi
    fi
    info "$5"
}
install_dependencies() {
    local PATH=/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin
    local media=ffmpeg ip=iproute2 fonts=fonts-dejavu-core python=python3 tool
    local need_media='Install FFmpeg 6.1+ and ffprobe from supported repositories, or use a newer distribution.'
    case "$manager" in
        dnf) media=ffmpeg-free ip=iproute fonts=dejavu-sans-fonts ;;
        pacman) fonts=ttf-dejavu python=python ;;
        unknown) media='FFmpeg 6.1+ (with ffprobe)' ip='ip and ss' fonts='system fonts' ;;
    esac
    set --
    for tool in curl tar gzip; do has_tools "$tool" || set -- "$@" "$tool"; done
    has_tools sha256sum install || set -- "$@" coreutils
    has_tools cmp || set -- "$@" diffutils
    has_tools ip ss || set -- "$@" "$ip"
    has_tools mpv || set -- "$@" mpv
    has_tools fc-match || set -- "$@" fontconfig
    # Ignore per-user fonts and avoid creating a font cache during --dry-run.
    [[ -n $(HOME=/dev/null XDG_CACHE_HOME=/dev/null fc-match -f '%{file}' sans-serif 2>/dev/null) ]] ||
        set -- "$@" "$fonts"
    [[ -s /etc/ssl/certs/ca-certificates.crt || -s /etc/pki/tls/certs/ca-bundle.crt ]] || set -- "$@" ca-certificates
    if ! media_ok; then
        if [[ $manager == dnf ]] && rpm -q --quiet ffmpeg; then
            info "Check the installed full FFmpeg package. $need_media"
        elif apt_has_version ffmpeg 6 1; then
            set -- "$@" "$media"
        else
            info "$need_media"
        fi
    fi
    if [[ $manager == unknown ]]; then
        (( $# == 0 )) || info "Install missing runtime dependencies with your distribution's package manager: $*."
    else
        if ! install_packages "$@"; then
            info "Could not install: $*. Check your repositories and install missing packages manually."
            [[ $mode != --dependencies-only ]] || return 1
        fi
        (( dry_run )) || media_ok || info "$need_media"
    fi
    if (( arm32 )); then
        optional_arm_tool "$python" python_ok 3 11 'YouTube on ARM32 needs system Python 3.11+.'
        optional_arm_tool nodejs js_ok 22 0 'YouTube on ARM32 needs system Node.js 22+ or Deno 2.3+; install a supported runtime system-wide.'
    fi
}
cc_works() { printf '#include <stdlib.h>\nint main(void) { return 0; }\n' | cc -x c - -o "$work/cc-probe" >/dev/null 2>&1; }
install_build_dependencies() {
    if ((dry_run)); then
        has_tools cc && return 0
    elif cc_works; then
        return
    fi
    case "$manager" in
        apt-get) install_packages build-essential ;;
        dnf) install_packages gcc binutils glibc-devel ;;
        pacman) install_packages gcc binutils glibc ;;
        unknown) info 'For source builds, install a C compiler, linker and libc development headers.'; return 0 ;;
    esac || die 'Could not install C build dependencies.'
    (( dry_run )) || cc_works || die 'A working system C compiler, linker and libc headers are needed to build LineUp.'
}

check_payload() {
    local path actual
    [[ -d $payload && ! -L $payload ]] || die 'Missing LineUp payload directory.'
    for path in architecture install.sh usr/bin/lineup usr/lib/systemd/system/lineup.service; do
        [[ -f $payload/$path && ! -L $payload/$path ]] || die "Invalid LineUp payload file: $path"
    done
    [[ -x $payload/install.sh && -x $payload/usr/bin/lineup ]] || die 'LineUp payload is not executable.'
    [[ $(<"$payload/architecture") == "$arch" ]] ||
        die "Unexpected LineUp architecture marker (expected $arch)."
    actual=$("$payload/usr/bin/lineup" --version) || die 'This LineUp binary cannot run on this system.'
    [[ $actual == "lineup $version" ]] || die "Unexpected LineUp version (expected lineup $version)."
}

verify_release() {
    local name="lineup-$version-linux-$arch" archive checksum
    archive=$name.tar.gz
    # Feed only one exact filename to sha256sum, never arbitrary manifest paths.
    checksum=$(awk -v target="$archive" '
        substr($0, 67) == target {
            if (++found > 1 || substr($0, 1, 64) !~ /^[0-9a-f]+$/ || substr($0, 65, 2) != "  ") exit 1
            print
        }
        END { if (!found) exit 1 }
    ' "$work/SHA256SUMS") || die "Invalid SHA256SUMS or missing checksum for $archive."
    (cd -- "$work" && printf '%s\n' "$checksum" | sha256sum --check --strict --status) ||
        die "SHA-256 verification failed for $archive."
    tar --no-same-owner --no-same-permissions -xzf "$work/$archive" -C "$work" -- "$name" ||
        die "Could not extract $archive."
    payload=$work/$name
    check_payload
}

get_release() {
    [[ $arch != native ]] || return 44
    local url="https://github.com/pbasista/lineup/releases/download/v$version"
    local archive="lineup-$version-linux-$arch.tar.gz"
    info "Downloading $archive from GitHub."
    fetch "$url/$archive" "$work/$archive" || {
        [[ $? == 44 ]] && return 44
        die "Could not download $archive."
    }
    fetch "$url/SHA256SUMS" "$work/SHA256SUMS" || die 'Could not download the release SHA256SUMS.'
    verify_release
}

prepare_rust() {
    local compiler
    compiler=$(rustc --version 2>/dev/null || :)
    if [[ $compiler =~ ^rustc\ 1\.([0-9]+)\. ]] && ((BASH_REMATCH[1] >= 88)) && cargo --version >/dev/null 2>&1; then
        return
    fi
    # Keep a temporary toolchain isolated from the user's Rust installation.
    info 'Downloading a temporary stable Rust toolchain from rustup.rs.'
    export RUSTUP_HOME="$work/rustup" CARGO_HOME="$work/cargo"
    unset RUSTUP_TOOLCHAIN
    fetch https://sh.rustup.rs "$work/rustup.sh" || die 'Rust installer unavailable.'
    # rustup's shell setup instructions don't apply to this temporary install.
    sh "$work/rustup.sh" -y --profile minimal --no-modify-path --default-toolchain stable >/dev/null
    export PATH="$CARGO_HOME/bin:$PATH"
}

build_source() {
    local src=$source_dir target
    if [[ -z $src ]]; then
        info "Fetching LineUp $version sources from GitHub."
        src="$work/source"
        mkdir "$src"
        local repo=https://codeload.github.com/pbasista/lineup/tar.gz/refs
        fetch "$repo/tags/v$version" "$work/source.tar.gz" || {
            info 'No release tag yet. Using the source branch provided with this installer.'
            fetch "$repo/heads/main" "$work/source.tar.gz" || die 'Could not download LineUp sources.'
        }
        tar -xzf "$work/source.tar.gz" --strip-components=1 -C "$src"
    fi
    [[ -f $src/Cargo.lock && -f $src/packaging/generic/install.sh ]] &&
        grep -Fqx "version = \"$version\"" "$src/Cargo.toml" || die "Expected LineUp $version sources in $src."
    if [[ -z $dest ]]; then install_build_dependencies; fi
    prepare_rust
    info 'Building LineUp with one job to limit memory use. This can take a while on a Pi.'
    target=$(realpath -m -- "${CARGO_TARGET_DIR:-$src/target}")
    (cd -- "$src" && cargo build --locked --release --jobs 1 --target-dir "$target")
    payload="$work/native"
    sh "$src/packaging/stage.sh" "$target/release/lineup" "$payload"
    install -m755 "$src/packaging/generic/install.sh" "$payload/install.sh"
    printf '%s\n' "$arch" > "$payload/architecture"
    check_payload
}

service_available() {
    local tool
    [[ -d /run/systemd/system ]] || return 1
    for tool in systemctl systemd-sysusers; do
        command -v "$tool" >/dev/null || return 1
    done
    systemctl show --property=Version >/dev/null 2>&1
}

install_personal() {
    local bin="$HOME/.local/bin/lineup"
    install -Dm755 "$payload/usr/bin/lineup" "$bin"
    info "Installed $bin. It will not start automatically."
    info 'Run this command as your normal user or add it to your startup manager:'
    printf '  %q' "$bin"
    if [[ -n $lan ]]; then printf ' --listen %s:8080' "$lan"; fi
    printf '\nOpen http://%s:8080 after startup.\n' "${lan:-127.0.0.1}"
}

private_ip() {
    local octet='(0|[1-9][0-9]?|1[0-9]{2}|2[0-4][0-9]|25[0-5])'
    [[ $1 =~ ^$octet\.$octet\.$octet\.$octet$ ]] || return 1
    case $1 in
        10.*|192.168.*|172.1[6-9].*|172.2[0-9].*|172.3[01].*) return 0 ;;
        *) return 1 ;;
    esac
}

# Ask about one concrete address, never silently expose an unauthenticated service.
choose_lan() {
    local ip reply
    [[ -t 0 && ! -e /etc/lineup/lineup.conf ]] || return 0
    ip=$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for (i=1; i<NF; i++) if ($i=="src") {print $(i+1); exit}}') || return 0
    private_ip "$ip" || return 0
    info 'No password: anyone who can reach LineUp can control it, view the TV and read saved camera links.'
    if read -r -p "Allow access on your trusted network at http://$ip:8080? [y/N] " reply &&
        [[ $reply == [Yy] || $reply == [Yy][Ee][Ss] ]]; then
        lan=$ip
    fi
}

main() {
    local mode=auto lan= dest= source_dir= dry_run=0 manual=0 payload arch distro manager elevate=
    while (($#)); do
        case $1 in
            --help|-h) usage; return ;;
            --dry-run) dry_run=1 ;;
            --manual) manual=1 ;;
            --source)
                [[ -d ${2:-} ]] || die 'Give --source a trusted checkout directory.'
                source_dir=$(realpath -- "$2"); shift ;;
            --lan|--local|--dependencies-only|--destdir)
                [[ $mode == auto ]] || die 'Choose just one of --lan, --local, --dependencies-only or --destdir.'
                mode=$1
                case $mode in
                    --lan)
                        private_ip "${2:-}" || die 'Give --lan a private IPv4 address.'
                        lan=$2; shift ;;
                    --destdir)
                        [[ -n ${2:-} ]] || die 'Give --destdir a staging directory.'
                        dest=$(realpath -m -- "$2"); shift
                        [[ $dest != / ]] || die 'Cannot stage files into the live root.' ;;
                esac ;;
            *) usage >&2; exit 2 ;;
        esac
        shift
    done
    [[ $mode != --dependencies-only || -z $source_dir ]] || die 'Cannot build with --dependencies-only.'
    if ((manual)) && [[ -n $dest || $mode == --dependencies-only ]]; then
        die 'Use --manual for an installation, not with --dependencies-only or --destdir.'
    fi
    [[ $(uname -s) == Linux ]] || die 'LineUp requires Linux.'
    detect_system
    detect_arch
    info "LineUp $version: $distro ($manager), $arch."
    if [[ -z $dest ]]; then
        ((dry_run || EUID != 0)) || die 'Run as your normal user, without sudo. The installer asks for privileges when needed.'
        if command -v sudo >/dev/null; then elevate=sudo
        elif command -v doas >/dev/null; then elevate=doas
        else
            info 'Neither sudo nor doas found. Skipping package changes and system service setup.'
            manager=unknown
            manual=1
        fi
        install_dependencies
        if [[ $mode == --dependencies-only ]]; then return; fi
        if ((!manual)) && ! service_available; then
            info 'Systemd startup unavailable. Installing for manual startup instead.'
            manual=1
        fi
        if ((!dry_run)) && ! (PATH=/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin; has_tools mpv && media_ok); then
            info 'Playback packages are missing or outdated. Install them before starting LineUp.'
            manual=1
        fi
        if ((!manual && !dry_run)) && ! has_tools ip ss; then
            info 'Cannot check network addresses and ports. Installing for manual startup instead.'
            manual=1
        fi
    fi
    if ((dry_run)); then
        if [[ -n $source_dir || $arch == native ]]; then
            if [[ -z $dest ]]; then install_build_dependencies; fi
            info "Would build LineUp $version from ${source_dir:-the GitHub source release}."
        else
            info "Would verify lineup-$version-linux-$arch.tar.gz against SHA256SUMS, or build from source if absent."
        fi
        if ((manual)); then
            info "Would install $HOME/.local/bin/lineup without automatic startup."
            return
        fi
        case $mode in
            --destdir) info "Would stage in $dest." ;;
            --lan) info "Would start the service at http://$lan:8080 on the trusted LAN." ;;
            --local) info 'Would start the service with existing settings or on localhost.' ;;
            *) info 'Would offer LAN access on a trusted network and start the system service.' ;;
        esac
        return
    fi

    # /tmp may be a small tmpfs or mounted noexec on the target device.
    mkdir -p -- "${XDG_CACHE_HOME:-$HOME/.cache}"
    work=$(mktemp -d "${XDG_CACHE_HOME:-$HOME/.cache}/lineup-install.XXXXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    trap 'exit 1' HUP INT TERM
    if [[ -n $source_dir ]]; then
        build_source
    else
        get_release || {
            [[ $? == 44 ]] || die 'Release installation failed.'
            info 'No prebuilt release for this system. Building from source.'
            build_source
        }
    fi
    if [[ -n $dest ]]; then
        "$payload/install.sh" --destdir "$dest"
    else
        if [[ $mode == auto ]]; then choose_lan; fi
        if ((manual)); then
            install_personal
        elif [[ -n $lan ]]; then
            as_root "$payload/install.sh" --lan "$lan"
        else
            as_root "$payload/install.sh"
        fi
    fi
}

if [[ ${BASH_SOURCE[0]:-$0} == "$0" ]]; then main "$@"; fi

# Sourced by the APK builders and runtime preparer. Keep archives out of the source tree.
lineup_android_scripts=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
LINEUP_ANDROID_CACHE=${LINEUP_ANDROID_CACHE:-$lineup_android_scripts/../../target/android-toolchain}
[[ $LINEUP_ANDROID_CACHE = /* ]] || LINEUP_ANDROID_CACHE=$PWD/$LINEUP_ANDROID_CACHE
export LINEUP_ANDROID_CACHE

lineup_die() { printf 'LineUp Android: %s\n' "$*" >&2; exit 2; }

lineup_require() {
    local cmd
    for cmd in "$@"; do
        command -v "$cmd" >/dev/null || lineup_die "Missing host tool: $cmd (see ANDROID.md)."
    done
}

lineup_executable() {
    local cmd
    cmd=$(command -v "$1") && [[ -x $cmd ]] || lineup_die "Executable not found: $1"
    [[ $cmd = /* ]] || cmd=$PWD/$cmd
    printf '%s\n' "$cmd"
}

lineup_match_digest() {
    local file=$1 digest=$2 actual
    case $digest in
        sha256:*) actual=$(sha256sum < "$file") || return ;;
        sha1:*) actual=$(sha1sum < "$file") || return ;;
        *) lineup_die "Unsupported digest: $digest" ;;
    esac
    [[ ${actual%% *} == "${digest#*:}" ]]
}

# Verify cache hits and publish only verified downloads; concurrent builds may share the cache.
lineup_fetch() (
    local url=$1 digest=$2 limit=$3 cached tmp
    [[ $url = https://* ]] || lineup_die "Not an HTTPS URL: $url"
    cached=$LINEUP_ANDROID_CACHE/downloads/${digest#*:}-${url##*/}
    if [[ -f $cached ]] && lineup_match_digest "$cached" "$digest"; then
        printf '%s\n' "$cached"
        exit
    fi
    umask 077
    mkdir -p -- "${cached%/*}" || exit
    tmp=$(mktemp "${cached%/*}/.download.XXXXXXXX") || exit
    trap 'rm -f -- "$tmp"' EXIT
    printf 'Downloading %s\n' "$url" >&2
    curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
        --retry 2 --connect-timeout 15 --max-time 1200 --max-filesize "$limit" -o "$tmp" "$url" || exit
    lineup_match_digest "$tmp" "$digest" || lineup_die "Checksum mismatch: $url"
    mv -fT -- "$tmp" "$cached" || exit
    printf '%s\n' "$cached"
)

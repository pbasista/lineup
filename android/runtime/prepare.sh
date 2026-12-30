#!/usr/bin/env bash
# Stage the CPython/QuickJS APK runtime and a metadata-only yt-dlp worker.
set -euo pipefail
[[ $# == 1 ]] || { echo "Usage: $0 APK_STAGING_DIR" >&2; exit 2; }
src=$(cd -- "$(dirname -- "$0")" && pwd)
source "$src/../../scripts/android/toolchain.sh"
lineup_require curl sha256sum tar xz gpg gpgv flock
if [[ -z ${PYTHON312:-} && -n ${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}} && ${LINEUP_MANAGED_SDK:-} != 1 ]]; then
    PYTHON312=$(command -v python3.12 || true)
fi
lineup_python
READELF=$(lineup_executable "${READELF:-readelf}")
export READELF LC_ALL=C PYTHONHASHSEED=0
out=$1
[[ $out = /* ]] || out=$PWD/$out
work=$(mktemp -d "${TMPDIR:-/tmp}/lineup-resolver.XXXXXXXX")
work=$(cd -- "$work" && pwd)
trap 'rm -rf -- "$work"' EXIT
export GNUPGHOME="$work/gnupg"
mkdir -m 700 -- "$GNUPGHOME"
cd -- "$work"
checked() {
    local archived
    archived=$(lineup_fetch "$1" "sha256:$3" "${4:-67108864}") || exit
    ln -s -- "$archived" "$2"
}

yt_ver=2026.12.12
python_ver=0.18.1
release=https://github.com/yt-dlp/yt-dlp/releases/download/$yt_ver
maven=https://repo.maven.apache.org/maven2/io/github/junkfood02/youtubedl-android/library/$python_ver
checked "$release/SHA2-256SUMS" SHA2-256SUMS 5c7f6f4e4a3be743b9e3bbf13f46a281e8441b8d921a4c4a55d639c0849b4949 65536
checked "$release/SHA2-256SUMS.sig" SHA2-256SUMS.sig eb756259fbea358bf5f61b47b812dc03c6f00e9ebc1127f46df57fbe4ba04548 65536
gpg --batch --quiet --dearmor --output "$work/yt-dlp.gpg" "$src/../../src/updater/yt-dlp-public.asc"
gpgv --keyring "$work/yt-dlp.gpg" SHA2-256SUMS.sig SHA2-256SUMS
checked "$release/yt-dlp" yt-dlp 64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf
grep -E '  yt-dlp$' SHA2-256SUMS | sha256sum --status -c -
checked "$maven/library-$python_ver.aar" python.aar 579b5fb480892b1abc2b218c2089699d52759cc8d7ba256bf876453f0365faef

mkdir notices
checked "https://raw.githubusercontent.com/yt-dlp/yt-dlp/$yt_ver/LICENSE" notices/yt-dlp 7e12e5df4bae12cb21581ba157ced20e1986a0508dd10d0e8a4ab9a4cf94e85c
checked https://raw.githubusercontent.com/yt-dlp/ejs/0.9.0/LICENSE notices/yt-dlp-ejs b5065838cbac452dfc855ba6e6e031481ad2c68406f70d21ead9321374653e6c
checked "https://raw.githubusercontent.com/yausername/youtubedl-android/$python_ver/LICENSE" notices/youtubedl-android 3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986
checked https://raw.githubusercontent.com/python/cpython/v3.12.11/LICENSE notices/CPython 3b2f81fe21d181c499c59a256c8e1968455d6689d269aa85373bfb6af41da3bf
checked https://bellard.org/quickjs/quickjs-2025-04-26.tar.xz quickjs.tar.xz 2f20074c25166ef6f781f381c50d57b502cb85d470d639abccebbef7954c83bf
tar -xOf quickjs.tar.xz quickjs-2025-04-26/LICENSE > notices/QuickJS
checked https://raw.githubusercontent.com/openssl/openssl/openssl-3.5.2/LICENSE.txt notices/OpenSSL 7d5450cb2d142651b8afa315b5f238efc805dad827d91ba367d8516bc9d49e7a
checked https://raw.githubusercontent.com/madler/zlib/v1.3.1/LICENSE notices/zlib 845efc77857d485d91fb3e0b884aaa929368c717ae8186b66fe1ed2495753243
checked https://raw.githubusercontent.com/libexpat/libexpat/R_2_7_3/expat/COPYING notices/Expat 31b15de82aa19a845156169a17a5488bf597e561b2c318d159ed583139b25e87
checked https://raw.githubusercontent.com/tukaani-project/xz/v5.8.1/COPYING.0BSD notices/liblzma 0b01625d853911cd0e2e088dcfb743261034a091bb379246cb25a14cc4c74bf1
checked https://raw.githubusercontent.com/libffi/libffi/v3.5.2/LICENSE notices/libffi d5699fa516968e3a1550e6c902b7441c78856f2603d61bedd0b0662a26655366
checked https://sourceware.org/pub/bzip2/bzip2-1.0.8.tar.gz bzip2.tar.gz ab5a03176ee106d3f0fa90e381da478ddae405918153cca248e682cd0c4a2269
tar -xOf bzip2.tar.gz bzip2-1.0.8/LICENSE > notices/bzip2

"$PYTHON312" -sSP "$src/package_runtime.py" "$work" "$out" "${LINEUP_RUNTIME_ABIS:-armeabi-v7a arm64-v8a}"

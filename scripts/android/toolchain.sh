# Sourced by the APK builders, before changing working directory.
source "$(dirname -- "${BASH_SOURCE[0]}")/downloads.sh"

lineup_ndk_version=27.3.13750724
lineup_rust_version=1.96.0
lineup_google_sdk=https://dl.google.com/android/repository

lineup_linux_host() {
    [[ $(uname -s) = Linux ]] || lineup_die 'The Android builders require a Linux host.'
    host=$(uname -m)
    case $host in
        x86_64|aarch64) ;;
        *) lineup_die "Unsupported Linux build host: $host" ;;
    esac
}

lineup_install_archive() (
    local dest=$1 digest=$2 url=$3 count=$4 archive tmp
    [[ -d $dest ]] && exit 0
    case $url in
        *.zip) lineup_require unzip ;;
        *.tar.gz) lineup_require tar ;;
        *) lineup_die "Unsupported archive: $url" ;;
    esac
    umask 077
    mkdir -p -- "${dest%/*}"
    exec {lock}>"$dest.lock"
    flock "$lock"
    [[ -d $dest ]] && exit 0
    archive=$(lineup_fetch "$url" "$digest" "$count") || exit
    tmp=$(mktemp -d "${dest%/*}/.unpack.XXXXXXXX")
    trap 'rm -rf -- "$tmp"' EXIT
    case $url in
        *.zip) unzip -q "$archive" -d "$tmp" ;;
        *.tar.gz) tar -xzf "$archive" --no-same-owner --no-same-permissions -C "$tmp" ;;
    esac
    local roots=("$tmp"/*)
    [[ ${#roots[@]} = 1 && -d ${roots[0]} ]] || lineup_die "Expected one top-level directory in $url"
    mv -T -- "${roots[0]}" "$dest"
)

lineup_android_license() {
    [[ ${LINEUP_ACCEPT_ANDROID_LICENSES:-} = 1 ]] || lineup_die \
        'Review https://developer.android.com/studio#terms, then set LINEUP_ACCEPT_ANDROID_LICENSES=1 to use the managed Android SDK or NDK; alternatively provide an existing installation.'
}

lineup_jdk() {
    local arch digest
    # An existing SDK can keep using its JDK from PATH, as in the original build.
    if [[ -z ${JAVA_HOME:-} && -n $sdk_override ]] && command -v javac >/dev/null; then
        lineup_require java javac jar keytool
        return
    fi
    if [[ -z ${JAVA_HOME:-} ]]; then
        case $host in
            x86_64) arch=x64; digest=d8afc263758141a66e0e3aafc321e783f7016696f4eaea067d340a269037d331 ;;
            aarch64) arch=aarch64; digest=83a52172678ec8975164648654869cb2e71d7c748b47aca94b29bbfa10c18e81 ;;
        esac
        JAVA_HOME=$LINEUP_ANDROID_CACHE/jdk-17.0.19+10-$host
        lineup_install_archive "$JAVA_HOME" "sha256:$digest" \
            "https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17.0.19%2B10/OpenJDK17U-jdk_${arch}_linux_hotspot_17.0.19_10.tar.gz" 200000000
    fi
    [[ $JAVA_HOME = /* ]] || JAVA_HOME=$PWD/$JAVA_HOME
    local tool
    for tool in java javac jar keytool; do
        [[ -x $JAVA_HOME/bin/$tool ]] || lineup_die "Missing $JAVA_HOME/bin/$tool; set JAVA_HOME to a JDK."
    done
    export JAVA_HOME PATH="$JAVA_HOME/bin:$PATH"
}

lineup_sdk() {
    sdk_override=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
    ANDROID_HOME=${sdk_override:-$LINEUP_ANDROID_CACHE/sdk}
    [[ $ANDROID_HOME = /* ]] || ANDROID_HOME=$PWD/$ANDROID_HOME
    tools=$ANDROID_HOME/build-tools/35.0.0
    platform=$ANDROID_HOME/platforms/android-35/android.jar
    export LINEUP_MANAGED_SDK=0
    if [[ -z $sdk_override ]]; then
        LINEUP_MANAGED_SDK=1
        if [[ $host = aarch64 && -z ${AAPT2:-} ]]; then
            AAPT2=$(command -v aapt2) || lineup_die 'Set AAPT2 to an ARM64-compatible aapt2, or supply an SDK with one via ANDROID_HOME.'
        fi
        lineup_android_license
        # Google publishes SHA-1 for these fixed SDK archives in repository2-3.xml.
        lineup_install_archive "${platform%/*}" sha1:0bb560a90a7a2cbd0dd8348224d518b638fe7949 \
            "$lineup_google_sdk/platform-35_r02.zip" 64273788
        lineup_install_archive "$tools" sha1:2cfaa0bbb2336e9ec18ed3ecea84fa2e2af607bc \
            "$lineup_google_sdk/build-tools_r35_linux.zip" 61958799
    fi
    local file
    for file in "$platform" "$tools/lib/d8.jar" "$tools/lib/apksigner.jar"; do
        [[ -s $file ]] || lineup_die "Missing $file; ANDROID_HOME must contain SDK platform 35 and build-tools 35.0.0."
    done
    aapt=$(lineup_executable "${AAPT2:-$tools/aapt2}") || lineup_die 'Set AAPT2 to an executable aapt2.'
    export ANDROID_HOME
}

lineup_ndk_select() {
    local sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
    ANDROID_NDK_HOME=${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}
    if [[ -z $ANDROID_NDK_HOME && -n $sdk && -d $sdk/ndk/$lineup_ndk_version ]]; then
        ANDROID_NDK_HOME=$sdk/ndk/$lineup_ndk_version
    fi
    ndk_override=$ANDROID_NDK_HOME
    if [[ -z $ANDROID_NDK_HOME ]]; then
        [[ $host = x86_64 ]] || lineup_die 'Set ANDROID_NDK_HOME to an NDK with host-compatible tools on ARM64.'
        lineup_android_license
    fi
}

lineup_ndk() {
    if [[ -z $ANDROID_NDK_HOME ]]; then
        ANDROID_NDK_HOME=$LINEUP_ANDROID_CACHE/ndk/$lineup_ndk_version
        lineup_install_archive "$ANDROID_NDK_HOME" sha1:22105e410cf29afcf163760cc95522b9fb981121 \
            "$lineup_google_sdk/android-ndk-r27d-linux.zip" 663956036
    fi
    [[ $ANDROID_NDK_HOME = /* ]] || ANDROID_NDK_HOME=$PWD/$ANDROID_NDK_HOME
    export ANDROID_NDK_HOME
    local prebuilt=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt
    # A sysroot-only NDK is sufficient when all tools are supplied externally.
    local ndk_bin=$prebuilt/linux-$host/bin candidate i triple clang key linker cc ar
    for candidate in "$ndk_bin" "$prebuilt/linux-arm64/bin" "$prebuilt"/*/bin; do
        if [[ -d $candidate ]]; then
            ndk_bin=$candidate
            break
        fi
    done
    for i in "${!abis[@]}"; do
        triple=${rust_targets[i]}
        clang=$ndk_bin/${clang_targets[i]}26-clang
        key=${triple^^}
        linker=CARGO_TARGET_${key//-/_}_LINKER
        cc=CC_${triple//-/_}
        ar=AR_${triple//-/_}
        export "$linker=${!linker:-$clang}" "$cc=${!cc:-$clang}" "$ar=${!ar:-$ndk_bin/llvm-ar}"
        lineup_require "${!linker}" "${!cc}" "${!ar}"
    done
}

lineup_abis() {
    local abi seen=' ' requested=${LINEUP_RUNTIME_ABIS:-armeabi-v7a arm64-v8a}
    read -r -a abis <<< "${requested//$'\n'/ }"
    ((${#abis[@]})) || lineup_die 'LINEUP_RUNTIME_ABIS must list one or both of armeabi-v7a and arm64-v8a.'
    rust_targets=()
    clang_targets=()
    for abi in "${abis[@]}"; do
        [[ $seen != *" $abi "* ]] || lineup_die "Duplicate ABI: $abi"
        seen+="$abi "
        case $abi in
            armeabi-v7a) rust_targets+=(armv7-linux-androideabi); clang_targets+=(armv7a-linux-androideabi) ;;
            arm64-v8a) rust_targets+=(aarch64-linux-android); clang_targets+=(aarch64-linux-android) ;;
            *) lineup_die "Unsupported ABI: $abi" ;;
        esac
    done
    export LINEUP_RUNTIME_ABIS="${abis[*]}"
}

lineup_rust_targets_present() {
    local target libdir
    for target in "${rust_targets[@]}"; do
        libdir=$(rustc --print target-libdir --target "$target") || return
        compgen -G "$libdir/libstd-*.rlib" >/dev/null || return 1
    done
}

lineup_install_rust() (
    local bootstrap=$1 digest archive tmp target
    umask 077
    mkdir -p -- "$bootstrap"
    exec {lock}>"$bootstrap/install.lock"
    flock "$lock"
    if [[ ! -x $bootstrap/bin/rustup ]]; then
        case $host in
            x86_64) digest=4acc9acc76d5079515b46346a485974457b5a79893cfb01112423c89aeb5aa10 ;;
            aarch64) digest=9732d6c5e2a098d3521fca8145d826ae0aaa067ef2385ead08e6feac88fa5792 ;;
        esac
        archive=$(lineup_fetch "https://static.rust-lang.org/rustup/archive/1.29.0/$host-unknown-linux-gnu/rustup-init" "sha256:$digest" 25000000) || exit
        tmp=$(mktemp -d "$bootstrap/.init.XXXXXXXX")
        trap 'rm -rf -- "$tmp"' EXIT
        install -m 755 -- "$archive" "$tmp/rustup-init"
        CARGO_HOME=$bootstrap RUSTUP_INIT_SKIP_PATH_CHECK=yes "$tmp/rustup-init" -y --no-modify-path --default-toolchain none
    fi
    if ! lineup_rust_targets_present 2>/dev/null; then
        local args=()
        for target in "${rust_targets[@]}"; do args+=(--target "$target"); done
        rustup toolchain install "$lineup_rust_version" --profile minimal --no-self-update "${args[@]}"
    fi
)

lineup_rust() {
    local system=${LINEUP_USE_SYSTEM_RUST:-auto}
    if [[ $system = 1 || -n ${RUSTUP_TOOLCHAIN:-} ]]; then
        lineup_require cargo rustc
        lineup_rust_targets_present || lineup_die "Install Rust target(s) ${rust_targets[*]} in your selected toolchain."
        return
    fi
    if [[ $system = auto && -n $sdk_override && -n $ndk_override ]] &&
        command -v cargo >/dev/null && lineup_rust_targets_present 2>/dev/null; then
        return
    fi
    local bootstrap=$LINEUP_ANDROID_CACHE/rustup-bin-$host
    export RUSTUP_HOME=$LINEUP_ANDROID_CACHE/rustup-$host RUSTUP_TOOLCHAIN=$lineup_rust_version
    export CARGO_HOME=${CARGO_HOME:-$LINEUP_ANDROID_CACHE/cargo}
    export PATH="$bootstrap/bin:$PATH"
    lineup_install_rust "$bootstrap"
}

lineup_python() {
    local digest
    if [[ -z ${PYTHON312:-} ]]; then
        lineup_linux_host
        case $host in
            x86_64) digest=15a3c9964e485f04d3c92739aca190616e09b2c4fac29b263432f6f29f00c6cf ;;
            aarch64) digest=df383a0992be93314880232c2ecbe9764ee65caee5f72a13ef672684fc7b8063 ;;
        esac
        local dest=$LINEUP_ANDROID_CACHE/python-3.12.11-20250612-$host
        lineup_install_archive "$dest" "sha256:$digest" \
            "https://github.com/astral-sh/python-build-standalone/releases/download/20250612/cpython-3.12.11%2B20250612-$host-unknown-linux-gnu-install_only_stripped.tar.gz" 35000000
        PYTHON312=$dest/bin/python3.12
    fi
    PYTHON312=$(lineup_executable "$PYTHON312") || lineup_die 'Set PYTHON312 to an executable Python 3.12.'
    "$PYTHON312" -sSP -c 'import sys; sys.exit(sys.version_info[:2] != (3, 12))' || lineup_die 'Python 3.12 is required (set PYTHON312).'
    export PYTHON312
}

#!/usr/bin/env bash
# Build the side-loadable APK. Release signing credentials never enter the tree.
set -euo pipefail
case "$#:${1:-}" in
    0:|1:--unsigned|1:--screenshots) ;;
    *) echo "Usage: $0 [--unsigned | --screenshots]" >&2; exit 2 ;;
esac
mode=${1:-}
export -n LINEUP_KEYSTORE_PASSWORD
src=$(cd -- "$(dirname -- "$0")" && pwd)
source "$src/../scripts/android/toolchain.sh"
source "$src/../scripts/android/media3.sh"
flags=()
unsigned=unsigned.apk
apk=lineup.apk
keystore=
case "$mode" in
    --screenshots)
        flags=(--debug-mode --rename-manifest-package org.lineup.screenshots --custom-package org.lineup.tv)
        unsigned=stage/screenshots-unsigned.apk
        apk=screenshots.apk
        ;;
    "")
        keystore=${LINEUP_KEYSTORE:-}
        if [[ -n $keystore ]]; then
            : "${LINEUP_KEYSTORE_PASSWORD:?Set LINEUP_KEYSTORE_PASSWORD}"
        else
            flags=(--debug-mode)
        fi
        ;;
esac
lineup_linux_host
lineup_require curl sha256sum sha1sum flock tar awk cc gpg gpgv patch
rsvg=$(lineup_executable "${RSVG_CONVERT:-rsvg-convert}")
READELF=$(lineup_executable "${READELF:-readelf}")
export READELF
if [[ -n ${PYTHON312:-} ]]; then
    PYTHON312=$(lineup_executable "$PYTHON312")
    export PYTHON312
fi
lineup_abis
lineup_ndk_select
lineup_sdk
lineup_jdk
lineup_ndk
lineup_rust
lineup_media3
out=$src/../target/android
mkdir -p "$out"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$out/rust}
[[ $CARGO_TARGET_DIR = /* ]] || CARGO_TARGET_DIR=$PWD/$CARGO_TARGET_DIR
cd "$out"
exec {build_lock}>.build.lock
flock "$build_lock"
lineup_rtsp_overlay "$out/media3-rtsp.jar"
rm -rf classes dex stage res gen
mkdir -p classes dex stage res/drawable-nodpi res/xml gen
version=$(awk -F'"' '/^version = /{print $2; exit}' "$src/../Cargo.toml")
export LINEUP_VERSION=$version
"$src/runtime/prepare.sh" "$PWD/stage"
cp "$src/network_security_config.xml" res/xml/
for i in "${!abis[@]}"; do
    abi=${abis[i]}
    triple=${rust_targets[i]}
    cargo build --locked --release --target "$triple" --manifest-path "$src/core/Cargo.toml"
    cp "$CARGO_TARGET_DIR/$triple/release/liblineup_tv.so" "stage/lib/$abi/"
done

"$rsvg" -w 192 -h 192 "$src/../web/lineup.svg" > res/drawable-nodpi/lineup.png
"$rsvg" -w 120 -h 120 --page-width 320 --page-height 180 --left 100 --top 30 --background-color '#101015' \
    "$src/../web/lineup.svg" > res/drawable-nodpi/banner.png
"$aapt" compile --dir res -o resources.zip
code=$(awk -F. '{ print $1*1000000+$2*1000+$3 }' <<< "$version")
"$aapt" link -I "$platform" --java gen --version-name "$version" --version-code "$code" "${flags[@]}" \
    --manifest "$src/AndroidManifest.xml" -o "$unsigned" resources.zip
javac --release 8 -cp "$media3_classpath" -d classes "$src"/java/*.java gen/org/lineup/tv/R.java
jar cf app.jar -C classes .
java -cp "$tools/lib/d8.jar" com.android.tools.r8.D8 --min-api 26 --lib "$platform" --output dex app.jar "${media3_jars[@]}"
(cd dex && jar uf "../$unsigned" *.dex)
(cd stage && jar uf "../$unsigned" lib assets)
if [[ $mode == --unsigned ]]; then
    echo "$PWD/$unsigned"
    exit
fi
if [[ -z $keystore ]]; then
    keystore=$PWD/debug.jks
    LINEUP_KEYSTORE_PASSWORD=android
    if [[ ! -s $keystore ]]; then
        keytool -genkeypair -keystore "$keystore" -storepass android -keypass android \
            -alias debug -keyalg RSA -keysize 2048 -validity 3650 -dname CN=LineUpDebug
    fi
fi
LINEUP_KEYSTORE_PASSWORD=$LINEUP_KEYSTORE_PASSWORD \
    java -jar "$tools/lib/apksigner.jar" sign --ks "$keystore" --ks-pass env:LINEUP_KEYSTORE_PASSWORD --out "$apk" "$unsigned"
java -jar "$tools/lib/apksigner.jar" verify --verbose "$apk"
echo "$PWD/$apk"

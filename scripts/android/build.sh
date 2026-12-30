#!/usr/bin/env bash
# Build only the disposable ADB probe, not a LineUp distribution APK.
set -euo pipefail
src=$(cd -- "$(dirname -- "$0")" && pwd)
source "$src/toolchain.sh"
source "$src/media3.sh"
lineup_linux_host
lineup_require curl sha256sum sha1sum flock
lineup_sdk
lineup_jdk
lineup_media3
out=$src/../../target/android-probe
mkdir -p "$out"
cd "$out"
exec {build_lock}>.build.lock
flock "$build_lock"

rm -rf classes dex
mkdir classes dex
mkdir -p assets
javac --release 8 -cp "$media3_classpath" -d classes "$src"/*.java
jar cf probe.jar -C classes .
java -cp "$tools/lib/d8.jar" com.android.tools.r8.D8 --min-api 26 --lib "$platform" --output dex probe.jar "${media3_jars[@]}"
"$aapt" link -I "$platform" -A assets --manifest "$src/AndroidManifest.xml" -o unsigned.apk
(cd dex && jar uf ../unsigned.apk *.dex)
if [[ ! -e probe.jks ]]; then
    keytool -genkeypair -keystore probe.jks -storepass android -keypass android \
        -alias debug -keyalg RSA -keysize 2048 -validity 365 -dname CN=LineUpProbe
fi
java -jar "$tools/lib/apksigner.jar" sign --ks probe.jks --ks-pass pass:android --out probe.apk unsigned.apk
echo "$PWD/probe.apk"

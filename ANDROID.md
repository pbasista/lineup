# LineUp on Android TV, phones and tablets

The experimental Android app runs directly on ARMv7 and ARM64 devices with Android 8 or later. It does not need a separate Linux host.

## Download and install

1. Download [lineup-0.2.1-android.apk](https://github.com/pbasista/lineup/releases/download/v0.2.1/lineup-0.2.1-android.apk) from the [0.2.1 release](https://github.com/pbasista/lineup/releases/tag/v0.2.1). Both ARM architectures are in the same file.
2. Open the APK on the device. On a TV, use a file manager to open it from a USB drive. If prompted, allow that file manager or browser to install unknown apps. You can revoke this permission after installation.
3. Select **Install**, then open **LineUp** from the launcher. On a phone or computer on the same network, scan the QR code or open the displayed address.

**Use a trusted network only.** The controller has no password. Without a private IPv4 address, it accepts connections only from the device itself.

To install from a computer instead, download `SHA256SUMS` beside the APK and connect the device with [ADB](https://developer.android.com/tools/adb):

```sh
grep -F '  lineup-0.2.1-android.apk' SHA256SUMS | sha256sum --check - &&
  adb install -r lineup-0.2.1-android.apk
```

**Updates:** install the newer release APK over the existing app to preserve data. Unlike Linux, Android updates its YouTube tools with the app. A local or CI debug build has a different signing key. Export your playlists before uninstalling a debug build: uninstalling erases the app’s data.

## Playback

Paste a YouTube video, [live broadcast](GUIDE.md#live-cameras-and-broadcasts) or playlist link in the browser. The TV remote, Android media controls and touchscreen operate the same player. During playback, **Back** shows the controls, closes an open menu or hides the controls. Use **Home** to leave LineUp. Video pauses when you leave; audio-only playback can continue in the background.

Android forwards remote keys; direct HDMI-CEC power and input switching are not available to ordinary apps. The foreground playback service starts when the app opens, not at boot.

LineUp tries port **8080** first. If another app such as Kodi is using it, LineUp tries 8081 through 8099 in order, then asks Android for an available port. It remembers the working port for future launches. Use the address on the TV if the network or port changes.

For a link containing both a video and a playlist, choose the clip or the entire playlist. Importing opens the destination playlist in your browser without starting playback. You can still control playback while the import runs.

**OSD** shows the resolution and refresh rate Android reports for the controls. **Video** shows the selected stream’s resolution and frame rate. A TV can present video independently of the controls; frames per second are not a measurement of the panel’s refresh rate.

During YouTube playback, press **Back** and select **Video quality**. Under **Resolution**, choose an available limit or let LineUp prioritize resolution or frame rate. For example, on a TV limited to 4K30, **Frame rate** favors 1080p60 over 4K30.

**Dynamic range** is independent. **Auto** prefers compatible HDR when available. **SDR only** requests a standard dynamic range stream. Both preferences are shared with the browser controller. A change can briefly interrupt playback while LineUp switches streams.

**Lower quality than expected?** The TV and browser show the stream actually playing. If a higher-quality check fails or YouTube no longer offers a previously available quality, LineUp can play a lower-quality stream and show the reason. Stop and play the clip again to request a fresh check. A 24 fps upload, an SDR recording or a resolution limit you selected is not itself a playback failure.

**Experimental D65 white-point correction** is off by default. It changes the mastering display white point sent to the decoder from (0.3127, 0.3127) to (0.3127, 0.3290) when those exact duplicate coordinates occur. It does not change the stored video, pixel values, brightness, transfer function or TV settings. Changing it during affected playback can briefly restart the decoder. It does not fix a TV applying SDR processing to HDR video. For comparison, you can [prepare an HEVC video track](#prepare-an-hevc-video-track).

When an older TV automatically advances to a partially watched VP9 video, playback may resume at a keyframe up to five seconds before the saved position. This avoids a pause while the decoder catches up. Select the video manually to resume at the exact position.

The browser controller and language catalogs are shared with Linux. Choose the browser language in the title bar and the TV language independently. The [user guide](GUIDE.md) covers playlists, Immich albums, cameras and compatible Kodi and Enigma2 remotes.

If the TV goes into standby during playback, LineUp resumes the clip when you turn the TV back on and return to LineUp. A clip you paused or stopped stays paused or stopped.

After 85 seconds of inactivity on a TV, LineUp replaces a paused or idle picture with a white logo on black. The logo moves every 10 seconds. Starting or resuming video clears this screen. On Android TV 8 and 9, an explicit video playback request can also bring LineUp back from Home. LineUp does not disable panel protection or wake a TV deliberately put in standby. If the television’s own screensaver remains visible, press a direction button on its remote.

For tunneled or UHD playback, the browser preview shows the controls over artwork marked **No live frame**. Other supported surfaces use a scaled image of the player. Previews never start a second video decoder.

## YouTube playback errors

**HTTP 302 before playback** is a redirect, not a refusal. YouTube can route one stream through several media servers. Earlier Android builds stopped after three requests, so three redirects followed by a valid response were reported as a failure. LineUp now follows up to ten redirects between HTTPS Google Video servers within the existing time limit. If a route loops or exceeds that limit, LineUp can try another stream or request fresh links. Sign-in requirements and rate limits are separate errors.

**A transfer that stops partway through** has already passed the initial check. For a temporary read failure, the Android player can request the remaining bytes instead of starting over. A successful second download alone does not establish why the first connection failed.

For diagnostics, run `adb logcat -s LineUpResolver:I LineUpHttp:I LineUpPlayback:W`. `max_redirects` is the longest redirect chain followed during stream verification. After an interrupted read, a `get-open` entry with `status=206` and a nonzero `range_start` indicates that the server accepted a partial request.

## Build and install

On **x86-64 Linux with glibc**, the build can provision its own toolchain without Gradle, Android Studio or `sudo`. The host needs Bash, GNU core utilities, a host C compiler and linker, `curl` with trusted CA certificates, `tar`, `unzip`, `xz`, `flock`, `gpg`, `gpgv`, `patch`, `readelf` and `rsvg-convert`. On Debian or Ubuntu, the corresponding packages include `build-essential ca-certificates curl unzip xz-utils util-linux gnupg patch binutils librsvg2-bin`.

Read the [Android SDK License Agreement](https://developer.android.com/studio#terms). If you accept it, run this from the repository root:

```sh
LINEUP_ACCEPT_ANDROID_LICENSES=1 android/build.sh
```

The first build downloads about 1 GB of toolchain archives and needs several GiB of disk space. Later builds reuse the cache in `target/android-toolchain`; set `LINEUP_ANDROID_CACHE` to keep it elsewhere. The managed versions are JDK 17.0.19+10, Android SDK platform 35 revision 2, build tools 35.0.0, NDK r27d, Rust 1.96.0 with the selected Android targets, and CPython 3.12.11. The build downloads SDK archives directly; there is no separate `sdkmanager` step. It checks direct HTTPS downloads against pinned digests (Google's published SHA-1 for SDK and NDK archives, SHA-256 for other inputs) and verifies the yt-dlp release signature. Rustup verifies the selected Rust release and its standard libraries, Cargo uses the checked-in lockfile, and Media3 and its packaged dependencies are pinned and verified.

To reuse an existing toolchain, set `ANDROID_HOME` (or `ANDROID_SDK_ROOT`) to an SDK containing platform 35 and build tools 35.0.0, and `ANDROID_NDK_HOME` (or `ANDROID_NDK_ROOT`) to a compatible NDK, r27 or newer. No license flag is needed when both are supplied. The build uses `JAVA_HOME` if set or the JDK on `PATH` when using an existing SDK. Set `PYTHON312` to select an installed Python 3.12; `python3.12` on `PATH` is also reused with an existing SDK. When both SDK and NDK are already installed, the build reuses Rust on `PATH` if it has the selected Android targets. Set `LINEUP_USE_SYSTEM_RUST=1` or `RUSTUP_TOOLCHAIN` to explicitly use an installed compiler:

```sh
rustup target add armv7-linux-androideabi aarch64-linux-android
LINEUP_USE_SYSTEM_RUST=1 android/build.sh
```

On **ARM64 Linux**, provide a host-compatible NDK via `ANDROID_NDK_HOME` and use `AAPT2` if your SDK's `aapt2` cannot run on the host. A native `aapt2` on `PATH` can be used when provisioning the SDK. JDK, Rust, Python, the platform JAR and Java-based build tools can still be provisioned. The build honors `CARGO_TARGET_DIR` and the per-target `CARGO_TARGET_*_LINKER`, `CC_*` and `AR_*` overrides for custom cross-toolchains. `RSVG_CONVERT` and `READELF` select those host executables.

Install with `adb` from your SDK platform-tools or your distribution:

```sh
adb install -r target/android/lineup.apk
adb shell am start -n org.lineup.tv/.PlayerActivity
```

The build signs with a local debug key unless `LINEUP_KEYSTORE` (absolute path) and `LINEUP_KEYSTORE_PASSWORD` are set. Keep the same signing key for upgrades. Use `android/build.sh --unsigned` to produce the non-debuggable `target/android/unsigned.apk` for a separate signing step. Set `LINEUP_RUNTIME_ABIS=armeabi-v7a` or `arm64-v8a` to build for just one ABI. Pinning the build inputs does not guarantee byte-identical APKs; ZIP timestamps and signing keys can differ. Runtime dependencies are packaged at build time; updating yt-dlp requires a new APK.

The Android player uses [Media3](https://developer.android.com/media/media3/exoplayer), MediaCodec and a persistent SurfaceView. Playback can start before a download finishes. The local cache stores media in private app storage and evicts old data to make room. Offline playback needs a complete copy of the selected tracks.

The APK uses Android's decoders, audio output and remote keys rather than Linux drivers, mpv or systemd. A separate worker resolves YouTube links with packaged CPython, QuickJS and yt-dlp.

## Prepare an HEVC video track

For TVs that display HEVC HDR correctly but wash out VP9 HDR, convert a **complete** local copy of the corresponding HDR video on a computer. Use the same edit and timing as the YouTube clip. The video ID is the 11 characters after `watch?v=`. You need Python 3, `ffprobe`, FFmpeg with 10-bit `libx265`, and `adb` connected to the TV.

```sh
id=f_NutDGrEDo
python3 scripts/android/prepare_hdr.py "$id" input.webm .
dir=/sdcard/Android/data/org.lineup.tv/files/hdr
adb shell mkdir -p "$dir"
adb push "$id.mp4" "$dir/$id.part"
adb shell mv "$dir/$id.part" "$dir/$id.mp4"
```

Play the [corresponding link](https://www.youtube.com/watch?v=f_NutDGrEDo) in **Auto**. Stop and start the clip if it was already loaded. LineUp uses the local picture with YouTube’s separate audio track and captions. This is not a standalone offline download. **SDR only** and audio-only playback ignore the file. With **Frame rate** selected, a faster YouTube stream takes precedence over a slower prepared track. Prepared files occupy TV storage outside the playback cache; remove one with `adb shell rm "$dir/$id.mp4"` when it is no longer needed.

The example is a BT.2111 HLG test pattern. Use short comparisons on OLED displays, or use the [moving HLG sunset](https://www.youtube.com/watch?v=YP_1IIQuKUc) with `id=YP_1IIQuKUc` and its matching source instead. The prepared track determines the resolution and frame rate, so use the highest quality the TV supports.

Preparation re-encodes the video and can take longer than its running time. No conversion runs on the TV. If your system FFmpeg only supports 8-bit encoding, add `--ffmpeg /path/to/ffmpeg` to select a 10-bit build.

## Testing the application

For a browser screenshot and a matching full-resolution Android TV capture, use the [screenshot harness](GUIDE.md#refresh-the-screenshots). Its APK has a separate app ID and does not replace LineUp.

For a playback workload, use a **fresh debug install before first launch**. Provide two short, compatible local MP4 or WebM videos with audio. Using two adjacent parts of a 4K HDR clip with a silent audio stream allows the tunnel to run without playing the source soundtrack. The files are copied only into the debug app's private directory.

```sh
python3 scripts/android/benchmark.py first.webm second.webm --seconds 65
adb logcat -d -s LineUpPlayback:I
```

Choose a duration long enough to cross both clips. The script exercises automatic transitions, controller polling, remote navigation and preview capture. Dismiss any screensaver first. If another window has focus, the script skips remote input.

Media3, Android and `AudioTrack` can report the same interruption. Do not add their counts together. `AudioFlinger` warnings near transitions are system-wide and may come from other apps. `gfxinfo` measures the interface, not video on the tunneled hardware plane. Check the TV picture for tearing and interruptions. The benchmark leaves the install and its data in place.

## Philips 43PUS6501/12

On this Android 8 TV, hardware playback of short 3840×2160 test clips at 30 fps reported no dropped frames for HEVC Main10 HDR or VP9 SDR. A six-second HEVC Main10 60 fps clip exceeded the advertised 4K decoder limit and dropped 107 frames. The TV does not advertise 10-bit VP9. A 60 fps YouTube video played as 1080p AVC SDR. These results describe decoding, not measured panel color or refresh rate.

## Earlier diagnostic probe: Philips 65OLED873

**HDR color.** On TPM171E `107.001.143.000` (`OC/4718`), Android's stock player and LineUp both sent PQ to the VP9 decoder, but the Philips picture processor logged gamma and BT.709. The stock player also logged gamma for [VP9 HLG](https://www.youtube.com/watch?v=YP_1IIQuKUc). The same footage in HEVC Main10 switched the processor to PQ or HLG respectively. HEVC PQ still switched correctly without static mastering or light-level SEI. The controller’s HDR label describes the stream, not measured panel output.

**Offline VP9 experiment.** The APK does not modify the TV. The [driver experiment](scripts/android/tpm171e/patch.py) accepts only the original `dtv_driver.ko` from this build and writes a separate file. It supplies the existing Philips picture processor with VP9 PQ/HLG and BT.2020 information, following the [decoder-to-display metadata model](https://github.com/TCLOpenSource/mt9653/blob/main/drivers/media/platform/mtk-pq/mt5870/mtk-pq-display/mtk_pq_display_b2r.c#L800-L829) on newer MediaTek platforms. No vendor binary is included.

```sh
cd scripts/android/tpm171e
uv run --with pyelftools --with ziglang==0.14.1 patch.py stock.ko hdr.ko
uv run --with pyelftools --with unicorn test_patch.py stock.ko hdr.ko
```

The tests run the stock and patched ARM code in an emulator, including the Philips HDR mode decision and BT.2020 status. They check PQ, HLG, SDR, same-size stream changes and HEVC priority when two decoders share an output. They cannot verify live timing, tone mapping or panel output.

On OC/4718, Android loads `/dtv_driver.ko` from the boot ramdisk, not `/system/vendor`. The experimental file is not a firmware update. Do not unload the running display driver or overwrite a boot image. A backup alone does not establish that the TV can restore it after a failed boot.

The TPM171E runs Android 8 (API 26), **32-bit ARMv7** on a quad-core MT5891 with Mali-T860. It reported 1.82 GiB RAM, a 192 MiB app heap and 6.1 GiB free storage. An ARM64-only APK would exclude it.

**Video.** The UI reports only 1920×1080 at 50 Hz. Media3 reports 3840×2160 for media. With a fixed-size SurfaceView the compositor acquired 3840×2160 buffers, and MediaTek's video path reported 3840×2160 at 50 or 60 Hz according to the source. Do not cap playback by the UI mode. The device advertises hardware AVC, HEVC and VP9 but no AV1 decoder. A 4K25 Main10 test passed HDR10 mastering metadata through the decoder. The display reports HDR10 and HLG.

The stock renderer scheduled 60 fps video against the 50 Hz UI clock, skipping 57–58 of 360 outputs per 4K clip even though the dropped-frame counter was zero. Hardware tunneling used the sideband video plane instead. These are local synthetic clips, not network throughput or optical measurements:

| Tunneled test | Duration | Render callbacks / input frames | Reported drops / skips / audio underruns |
|---|---:|---:|---:|
| AVC 1080p60 | 60 s | 3596 / 3600 | 0 / 0 / 0 |
| HEVC 2160p60, animated controls | 30 s | 1797 / 1800 | 0 / 0 / 0 |
| HEVC 2160p60, bounded buffer and controls | 30 s | 1796–1797 / 1800 | 0 / 0 / 0 |
| VP9 2160p60, bounded buffer | 30 s | 1797 / 1800 | 0 / 0 / 0 |

Tunneled counters ended a few frames short; SurfaceFlinger cannot time individual sideband frames. Prefer tunneling when it activates and passes a device test. Verify the selected tracks, not just the codec list: split 4K60 VP9 with Opus and WebVTT worked here. Removing UI-clock snapping alone was unreliable: one 30 s VP9 run dropped 33 frames and had two audio underruns. Test a fallback separately. Recreating the player between clips cost 464–731 ms from end to next video; retain it and queue the next source.

With a 16 MiB Media3 buffer target and progress updates every 200 ms, the HEVC controls runs used 42–47 MiB app PSS near completion versus 119 MiB with defaults and continuous redraw. App CPU time fell from 36.3 to 22.0–22.5 seconds over the same 30 seconds of media. PSS excludes some driver allocations. No usable power or thermal sensors were exposed to ADB.

Two tunnel limitations matter for LineUp. An ADB screenshot captured the controls but not the video; use artwork or a separately decoded preview when capture is unavailable. Seeking past the end by targeting the final millisecond stalled on this firmware. Advance to the next item or pass instead. ADB-injected D-pad events exercised the controls; physical remote mapping and TV power control remain unverified.

**Photos.** In five-second pan tests in the 1080p UI, a 4K JPEG produced 299–300 window frames. A 4096×3072 ARGB bitmap alone occupied the entire 48 MiB HWUI texture cache and produced only 19 frames. Decoding it at 2048×1536 produced 298; a full-size hardware bitmap produced 202. Decode ahead and size textures to the viewport and zoom budget. Android's bitmap decoder could not open the 10-bit PQ HEIF sample. The UI did not advertise wide gamut; SDR readback clipped highlights even when HDR was requested. Use an SDR rendition or explicit tone mapping for this path. This does not establish panel color accuracy or native 4K still presentation.

**YouTube.** A separate temporary experiment staged the [ARMv7 runtime from youtubedl-android 0.18.1](https://repo.maven.apache.org/maven2/io/github/junkfood02/youtubedl-android/library/0.18.1/) and yt-dlp 2026.12.12 in private storage. CPython 3.12.11 took 22.3 s to initialize with source modules versus 5.7 s with precompiled standard-library and extractor bytecode. A persistent worker resolved the same public video again in 2.0 s and a small playlist in 0.86–1.33 s. One other test ID returned no playable formats. QuickJS ran a standalone test, not network challenges.

An app-launched worker resolved `jNQXAC9IVRw` on the TV, fetched separate 240p AVC and AAC files, and played them with Media3. From starting extraction to first video took about 12 s, including full downloads; a seek reached the target frame in 273 ms. With the extractor removed, local replay rendered all 284 frames. Prewarm the worker and stream into the cache rather than waiting for full files. The reusable probe below intentionally does not distribute or launch Python. Still to validate: real UHD YouTube delivery, JavaScript-dependent extraction, signed runtime packaging on newer Android, updates, and prolonged thermal stability.

## Running the Android TV probe

The probe uses the same JDK, SDK and verified Media3 inputs as [the app build](#build-and-install), but does not need the NDK, Rust or Python. If provisioning the SDK, read and accept the Android SDK License Agreement as described above; omit the acceptance flag if using an existing SDK. Use an authorized ADB connection to a test device with Android 8 or later. Set `ANDROID_SERIAL` if more than one device is connected.

```sh
LINEUP_ACCEPT_ANDROID_LICENSES=1 scripts/android/build.sh
adb install -t target/android-probe/probe.apk
adb shell am start -n org.lineup.probe/.ProbeActivity
adb shell 'run-as org.lineup.probe mkdir -p files'
adb shell -T 'run-as org.lineup.probe sh -c "cat > files/avc.mp4"' < samples/h264-1080p60.mp4
adb shell am start -n org.lineup.probe/.ProbeActivity --es files avc.mp4 --ez fixed true
```

Watch `adb logcat -s LineUpProbe:I` in another terminal. Wait for `INVENTORY_DONE`, `PLAYBACK_DONE` or `PHOTO_DONE` between runs. Playback is muted inside the player. Remove the probe and its private fixtures with `adb uninstall org.lineup.probe`.

- `--es files` takes comma-separated local basenames. Use `video.mp4|audio.m4a|captions.vtt` for split streams; quote pipes for both shells. Serial runs rebuild the player between clips. `--ei loops 5 --ez gapless true` repeats one fixture in the same player.
- `--ez fixed true` requests coded-size surface buffers. Compare `--ez tunnel true` (check `tunnelActive`), `--ez unsnapped true` (experimental scheduling without the UI display clock) and the standard renderer. `--ez audio true` disables video. `--ez seek true` seeks from one quarter to halfway.
- `--ez osd true` draws controls. `--ei redrawMs 200` limits progress updates instead of animating every frame. `--ei bufferMiB 16` sets the Media3 load-control target, not a process memory limit.
- `--ez photos true` runs synthetic 4K and 12 MP pan/zoom and color tests. Compare `--ez hardware true` for hardware bitmaps and `--ez sample true` for half-size decoding of the larger JPEG. Optionally put a BT.2020/PQ HEIF still in `target/android-probe/assets/photo-hdr-pq.heic` before building. FrameMetrics describes the app window; PixelCopy does not measure panel luminance.

## Distribution checks

Before publishing an APK, verify sustained UHD playback, interruptions, upgrades and [16 KB page support](https://developer.android.com/guide/practices/page-sizes) on real devices. Test newer Android restrictions on foreground service starts, LAN access and native library execution separately from Android 8. A successful debug build or an earlier probe result is not device certification.

Before pushing the first release tag, create the `android-release` environment in GitHub **Settings → Environments**. Allow only `v*` tags to deploy to it, and restrict who can create or change those tags with a repository ruleset. Tag only reviewed commits. Generate the release key once, outside the checkout, and securely back up both the keystore and its password:

```sh
umask 077
keytool -genkeypair -storetype PKCS12 -keystore lineup-release.p12 -alias lineup \
  -keyalg RSA -keysize 3072 -validity 10000 -dname 'CN=LineUp'
```

In **Settings → Environments → android-release → Environment secrets**, add `LINEUP_ANDROID_KEYSTORE_PASSWORD` with the keystore password and `LINEUP_ANDROID_KEYSTORE_B64` with the one-line output of the following command. Treat the encoded value as a private key. Do not commit it or put it in a workflow file.

```sh
base64 -w0 /path/to/lineup-release.p12
```

Keep reusing this key for releases. Only signing on a pushed `v*` tag uses the environment secrets. Without them the workflow fails before publishing either the APK or the Linux archives; it never falls back to a debug key.

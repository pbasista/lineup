# Android feasibility study

**Status: proposed, not implemented.** The Linux archives are not Android applications. A standalone APK for Android TV, tablets and phones is feasible, but needs Android-specific playback, lifecycle and extraction integrations. Do not advertise support until tested on ordinary, unmodified devices.

## What to keep

Share the Rust controller, web application, playlists, history, HTTP API, SponsorBlock and Immich logic. Isolate OS-specific file handling and adapt the cache to app-private storage. Build a Rust shared library with the [Android NDK and cargo-ndk](https://github.com/bbqsrc/cargo-ndk) and expose a small command/event bridge to Kotlin. Keep the existing Linux backends for mpv, systemd, DRM, hardware discovery and CEC.

## First experiment: real YouTube playback

Prove this before restructuring the Linux application. Android [restricts execution of downloaded binaries](https://developer.android.com/about/versions/10/behavior-changes-10#execute-only-system). A static musl executable does not solve this or provide mpv, Python or a JavaScript runtime. Compare [youtubedl-android](https://github.com/yausername/youtubedl-android) against [embedded CPython](https://docs.python.org/3/using/android.html) with a persistent yt-dlp worker. Verify a current compatible Python, [yt-dlp EJS and JavaScript runtime](https://github.com/yt-dlp/yt-dlp/wiki/EJS), including how JS challenges actually execute under Android's process restrictions. Evaluate modern QuickJS-NG. Package native code with the signed application. Validate update policy, distribution rights and a reliable update channel before promising automatic extractor updates.

Resolve real playlists and videos, play split video/audio tracks, switch subtitles and seek. Measure cold and warm starts, audio underruns, sustained 1080p60 frame drops, CPU, memory and power on a modest TV device. The result must not need root, Termux or a separate Linux host.

## Implementation sequence if the experiment succeeds

1. Extract portable player, storage, resolver and hardware boundaries. Test Linux behavior unchanged. Build the Android library for ARM64, ARMv7 and x86-64 where dependencies support them.
2. Use [Media3 ExoPlayer and a media session service](https://developer.android.com/media/media3/session/background-playback), MediaCodec and [SurfaceView](https://developer.android.com/media/media3/ui/surface). Disable video decoding in audio mode. Adapt to [HDMI, built-in, Bluetooth and other outputs](https://developer.android.com/training/tv/playback/audio-capabilities) and route changes. Add capability reporting, cache replay, SponsorBlock, slideshows and capture of the application's own surfaces where possible.
3. Provide a [TV launcher](https://developer.android.com/training/tv/start/start), D-pad and media-key navigation and a touch-enabled playback OSD on mobile. Show the trusted-LAN controller address, QR code and quality recommendation on startup. Offer to open the loopback controller in a browser on first launch, without assuming the TV has a browser. Keep configuration in the existing web UI. Handle [LAN permission](https://developer.android.com/privacy-and-security/local-network-permission), denial, network changes and loopback-only operation.
4. Test playback interruption, sleep, audio focus and recovery. [Direct HDMI-CEC commands](https://source.android.com/docs/devices/tv/hdmi-cec) require privileged system access. Use remote keys forwarded by Android; do not promise input switching or TV wake. [Android 15 and later](https://developer.android.com/about/versions/15/changes/foreground-service-types) restrict starting media playback services at boot. Test dedicated launcher deployments separately from ordinary user-initiated startup.
5. Build signed APKs in CI, test clean installation and upgrades on real TV, phone and tablet devices, verify [16 KB page support](https://developer.android.com/guide/practices/page-sizes) for all native libraries, and publish only verified architectures and features.

# LineUp changelog

## 0.2.0

- Run LineUp directly on Android TV, phones and tablets with the [experimental Android APK](ANDROID.md#download-and-install). It requires Android 8 or later on ARMv7 or ARM64. Use the same browser controller as Linux, a remote or touch controls.
- Play YouTube videos on Android with hardware decoding and HDR where supported. Select audio tracks and subtitles, skip SponsorBlock segments and download fully cached clips or their audio.
- On Android, show Immich albums, play camera streams and control playback through compatible Kodi or Enigma2 remotes. LineUp uses the standard Kodi ports when available and reports Android TV standby status.
- Android TV resumes video after standby if it was playing when the TV turned off. Manually paused clips stay paused.
- Open the Android controller using the TV’s verified LAN DNS name as well as its IP address.
- Choose whether YouTube playback favors resolution or frame rate on Linux and Android.
- On Raspberry Pi 3 with 64-bit Arch Linux ARM, the installer offers optional H.264 decoding and optimized HDMI output. Run `lineup --verify-playback` to check local playback devices without waking the TV.
- The controller identifies the player in the top bar. Select its version to open the corresponding GitHub release. The TV welcome screen shows the number of connected browser tabs.

## 0.1.2

- Stop and resume clips and Immich albums without losing your place. Stop background music separately from a slideshow.
- Choose shared albums in Photos, scroll through albums and pictures, and click a photo to show it on TV. Albums default to oldest first, with separate ordering for each album and a full-screen panning layout.
- On compatible Raspberry Pi displays, the optional mpv package pans photos in hardware at up to 60 Hz, including slow movements smaller than one pixel per frame. Local H.264 files can use the Pi decoder within the tested playback limits.
- Browse and present shared albums from Immich 4.
- Select multiple Immich albums directly on their covers, arrange the playback order and play the selection without saving it first.
- Change video playback and sound during a slideshow without restarting it. Create a saved presentation from an album or a selection of items.
- Keep HDMI audio when switching between music and slideshow videos. Optionally boost quiet recordings in Settings.
- During slideshows, use Left and Right to select TV controls and Up and Down to change slides.
- Convert photo previews tagged with PQ or HLG in their RGB ICC profile for SDR displays. Existing SDR renditions keep their original brightness.
- Play wakes compatible TVs and selects the HDMI input by default. This can be disabled in Settings.
- All playlists can be renamed and deleted, including the first one. New YouTube playlists include the channel name when available.

## 0.1.1

- Playback tests retry temporary decoder startup failures and distinguish them from performance limits. The Hardware tab shows recent results and when a previous verified recommendation was kept.
- Automatic audio prefers a connected HDMI output. Settings shows the active output during playback.
- TV controls keep the same size when playback starts and stops.
- Updated all eight translations. Long TV instructions fit on screen, and the activity log distinguishes the built-in queue from a playlist named “Queue”.

## 0.1.0 — Initial release

- Install dependencies and the system service with one Linux installer. It verifies a matching release or builds from source.
- Play YouTube videos and music on Linux. Use a shared browser controller or a TV remote over HDMI-CEC.
- Import playlists, reorder clips, set repeat limits and resume from saved positions. Undo and redo changes across controllers.
- Choose audio and subtitle languages, skip selected SponsorBlock categories, and download complete cached clips or soundtracks.
- Browse Immich photos and videos. Show a slideshow with music or make albums available offline.
- Discover ONVIF cameras and play HTTP, RTSP and Tvheadend streams. If video exceeds the device’s limits, view periodic snapshots with live audio where available.
- Test audio and video outputs, check hardware decoding, preview the TV and set an idle standby timer.
- Control playback and TV power with compatible Kodi and Enigma2 remotes.

[Install on Linux](README.md#install-on-linux) · [Install on Android](README.md#install-on-android) · [User guide](GUIDE.md)

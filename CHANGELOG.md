# LineUp changelog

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

See [installation](README.md#install-on-linux) and the [user guide](GUIDE.md).

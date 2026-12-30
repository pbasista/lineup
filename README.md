# <img src="web/lineup.svg#baseline" width="33" height="33" align="bottom" alt=""> LineUp

LineUp is a **browser-controlled media player for Linux and Android**. Use a browser on your phone or computer to paste links, manage playlists, control playback and see what’s on the TV. LineUp plays YouTube videos, music, live streams and Immich albums on the device running the player.

[![LineUp browser controller showing playlists, playback controls and the TV preview](screenshots/controller.png)](screenshots/controller.png)

[Install on Linux](#install-on-linux) · [Install on Android](#install-on-android) · [Play a clip](#play-a-clip)

**Use a trusted network only.** There is no password. Anyone who can reach LineUp can control it, view the TV picture and read saved camera links. Do not forward its ports to the internet.

## Install on Linux

On a dedicated Linux player, such as a Raspberry Pi running Raspberry Pi OS Lite (Trixie) or Arch Linux ARM, connect the TV or speakers and join your home network. For a computer running a desktop, use the [desktop instructions](GUIDE.md#desktop).

Run this on the player as your normal user. You need Bash and curl. The installer uses sudo or doas for system changes.

```sh
curl -fsSL https://raw.githubusercontent.com/pbasista/lineup/main/install.sh -o lineup-install.sh && bash lineup-install.sh
```

The [installer](https://github.com/pbasista/lineup/blob/main/install.sh) installs dependencies and verifies the release for your processor. If there is no matching binary, it builds from source. Answer **y** at the network prompt to allow phone control. Otherwise, a new installation accepts local connections only.

On a Raspberry Pi 3 running 64-bit Arch Linux ARM, the installer also offers [hardware acceleration](GUIDE.md#raspberry-pi-3-on-arch-linux-arm). It leaves the system player and boot settings in place.

With systemd, LineUp starts immediately and at each boot. Otherwise, run the startup command printed by the installer. [Supported systems and manual installation](GUIDE.md#other-linux-systems)

## Install on Android

Android support is experimental. One APK supports Android TV, phones and tablets running Android 8 or later on ARMv7 or ARM64. No separate computer is needed for playback.

1. Download [lineup-0.2.0-android.apk](https://github.com/pbasista/lineup/releases/download/v0.2.0/lineup-0.2.0-android.apk). On a TV, you can copy it to a USB drive.
2. Open the APK on the device, allow installation from that source if prompted, then select **Install**.
3. Open **LineUp** from the launcher. Use the TV remote or touch controls during playback.

[Android setup, updates and playback limitations](ANDROID.md#download-and-install)

## Play a clip

From a phone or computer on the same network, scan the QR code or open the address shown by LineUp. Use the displayed port, which may differ from `8080`.

In **Playback**, paste a YouTube link and select **Play now** beside the clip. Audio and video play on the player, not in the browser. Press **Back** on the remote to show the controls.

On Linux, the first clip may wait while LineUp downloads its YouTube tools. Enable HDMI-CEC to use the TV remote. If you hear sound but see no video, stop playback and select **Hardware → Test playback** with the TV on.

## On the TV

| Linux | Android TV |
| --- | --- |
| **Full-screen video** [![Video with playback controls on Linux](screenshots/tv-video.jpg)](screenshots/tv-video.jpg) | **Full-screen video** [![Video with playback controls on Android TV](screenshots/android-video.png)](screenshots/android-video.png) |
| **Audio only** [![J.Fla’s cover of 2002 playing on Linux](screenshots/tv.jpg)](screenshots/tv.jpg) | **Audio only** [![The same clip playing on Android TV](screenshots/android.png)](screenshots/android.png) |

[Setup and troubleshooting](GUIDE.md#troubleshooting) · [Playlists and TV controls](GUIDE.md#playback-and-playlists) · [Cameras](GUIDE.md#live-cameras-and-broadcasts) · [Immich](GUIDE.md#immich-photos-and-videos) · [Kodi and Enigma2](GUIDE.md#kodi-and-enigma2-remotes)

[Changelog](CHANGELOG.md) · [EUPL-1.2](LICENSE) · [Third-party notices](https://github.com/pbasista/lineup/blob/main/packaging/copyright)

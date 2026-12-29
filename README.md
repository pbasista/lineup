# <img src="web/lineup.svg" width="40" height="40" align="middle" alt=""> LineUp

LineUp plays YouTube videos, music and live streams on a Linux computer connected to a TV or speakers. A browser on your phone or computer controls the player. You can also show photos from Immich and use a TV remote over HDMI-CEC.

| TV · audio only | Browser · playback and playlists |
| --- | --- |
| [![TV showing the cover image, recent scenes and upcoming clips](screenshots/tv.jpg)](screenshots/tv.jpg) | [![Browser showing the same song, three playlists and a TV preview](screenshots/controller.png)](screenshots/controller.png) |

## Install on Linux

On a dedicated Linux player, such as a Raspberry Pi running Raspberry Pi OS Lite (Trixie) or Arch Linux ARM, connect the TV or speakers and join your home network. For a computer running a desktop, use the [desktop instructions](GUIDE.md#desktop).

**Use a trusted network only.** There is no password. Anyone who can reach LineUp can control it, view the TV picture and read saved camera links. Do not forward its port to the internet.

Run this on the player as your normal user. You need Bash and curl. The installer uses sudo or doas for system changes.

```sh
curl -fsSL https://raw.githubusercontent.com/pbasista/lineup/main/install.sh -o lineup-install.sh && bash lineup-install.sh
```

The [installer](https://github.com/pbasista/lineup/blob/main/install.sh) installs dependencies and verifies the release for your processor. If there is no matching binary, it builds from source. Answer **y** at the network prompt to allow phone control. Otherwise, a new installation accepts local connections only.

[Supported systems and manual installation](GUIDE.md#other-linux-systems)

## Play a clip

With systemd, LineUp starts immediately and at each boot. Otherwise, run the startup command printed by the installer.

On the same network, scan the TV’s QR code or open the printed address, for example `http://192.168.1.20:8080`.

In **Playback**, paste a YouTube link and select **Play now** beside the clip. The first clip may wait while LineUp downloads its YouTube tools. Audio and video play on the player, not in the browser.

If you hear sound but see no video, stop playback and select **Hardware → Test playback** with the TV on. To use the TV remote, enable HDMI-CEC on the TV and press **Back** to show the controls.

[Setup and troubleshooting](GUIDE.md#troubleshooting) · [Playlists and TV controls](GUIDE.md#playback-and-playlists) · [Cameras](GUIDE.md#live-cameras-and-broadcasts) · [Immich](GUIDE.md#immich-photos-and-videos) · [Kodi and Enigma2](GUIDE.md#kodi-and-enigma2-remotes)

[Changelog](CHANGELOG.md) · [EUPL-1.2](LICENSE) · [Third-party notices](https://github.com/pbasista/lineup/blob/main/packaging/copyright)

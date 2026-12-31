# LineUp guide

[Install on Linux](README.md#install-on-linux) · [Install on Android](README.md#install-on-android) · [Troubleshooting](#troubleshooting) · [Playback](#playback-and-playlists) · [TV remote](#tv-remote) · [Cameras](#live-cameras-and-broadcasts) · [Photos](#immich-photos-and-videos) · [Other remotes](#kodi-and-enigma2-remotes) · [Administration](#administration)

## Android TV, phones and tablets

The experimental [Android app](ANDROID.md#download-and-install) runs on ARMv7 and ARM64 devices with Android 8 or later. Open LineUp to start the player and its browser controller. It does not start at boot. Use the [address shown on the device](#network-access).

Android uses the device’s media decoders and audio output. There is no Linux service, mpv installation or separate YouTube tool download. Install a newer signed APK to update the app and its YouTube tools. See [Android playback](ANDROID.md#playback) for HDR, remote controls, standby and previews.

## Other Linux systems

The [installer](README.md#install-on-linux) uses the system repositories on Debian, Raspberry Pi OS and Ubuntu (`apt-get`), Arch Linux and Arch Linux ARM (`pacman`), or Fedora (`dnf`). Start with a current system, such as Debian 13, Raspberry Pi OS Trixie or Ubuntu 24.04. Debian 12’s standard FFmpeg is too old.

Run `bash lineup-install.sh --dry-run` to preview the steps. To skip the network question, use `--local` or `--lan 192.168.1.20` with the player’s private address. Existing settings are preserved. The installer does not change firewall rules. See [Network access](#network-access) if no address is offered.

Without a running systemd or permission to install a service, LineUp installs to `~/.local/bin/lineup` without starting. Use the printed command to start it yourself or configure your startup manager to run that command as your user. `--manual` selects this mode explicitly. If no supported package manager is available, install any missing requirements below with your system’s tools.

LineUp needs exclusive access to the display and audio output. Do not start the service alongside a desktop, Kodi or another player on the same display. For speakers only, no display is needed. The service has its own library, separate from a copy run in your personal account.

### Manual installation

To install just the runtime packages, run `bash lineup-install.sh --dependencies-only`. Otherwise install mpv, FFmpeg **6.1 or later** with ffprobe, Fontconfig, a system font, CA certificates and `ip` and `ss` yourself.

Download `SHA256SUMS` and the matching archive from [Releases](https://github.com/pbasista/lineup/releases) into one folder. Choose the installed system’s architecture, not just the kernel’s. On Debian, `dpkg --print-architecture` distinguishes 32-bit programs on a 64-bit ARM kernel.

| Linux system | Archive |
| --- | --- |
| ARM64 (`arm64`, `aarch64`) | `lineup-0.2.1-linux-aarch64.tar.gz` |
| Intel or AMD 64-bit (`amd64`, `x86_64`) | `lineup-0.2.1-linux-x86_64.tar.gz` |
| ARM32 (`armhf`, ARMv7 hard-float or newer) | `lineup-0.2.1-linux-armv7.tar.gz` |

For YouTube, LineUp installs and verifies yt-dlp. It uses system Deno 2.3+ or Node.js 22+ if present. On 64-bit ARM and x86 with glibc 2.27+, it can install Deno itself. On 32-bit ARM or musl, install a supported JavaScript runtime system-wide first. The portable yt-dlp fallback on ARM32 also needs system Python 3.11+.

On 32-bit ARM, some distributions provide only an older Node.js. Install a supported runtime system-wide or use a 64-bit OS on a compatible Pi.

Verify and extract the archive, substituting its filename:

```sh
archive=lineup-0.2.1-linux-aarch64.tar.gz
grep -F "  $archive" SHA256SUMS | sha256sum --check - && tar -xzf "$archive"
```

For the system service, run `sudo "./${archive%.tar.gz}/install.sh" --lan 192.168.1.20` in the same terminal with the player’s private address. This is the offline installer inside the archive, not the download script.

### Desktop

Download the [installer](https://raw.githubusercontent.com/pbasista/lineup/main/install.sh) as `lineup-install.sh`. Run `bash lineup-install.sh --manual --local`, then `~/.local/bin/lineup`.

If you used [manual installation](#manual-installation) instead, skip the system service step. From the extracted folder, run:

```sh
./usr/bin/lineup
```

Open [http://127.0.0.1:8080](http://127.0.0.1:8080) on **that computer**. Leave the terminal open. Press Ctrl+C to stop. To use a phone, see [Network access](#network-access).

### Build from source

For a native installation, use [current stable Rust and Cargo](https://rustup.rs/), a C compiler and the Linux dependencies above. Debian’s `build-essential` or Arch’s `base-devel` supplies the build tools. Use the source folder containing `Cargo.toml`. The web interface is included; there is no separate frontend build.

For a personal installation, run:

```sh
cargo install --locked --path . --jobs 1
~/.cargo/bin/lineup
```

To update, repeat the installation from the new source and restart LineUp. Native builds can use local ALSA, VA-API and TurboJPEG libraries that the static releases cannot load. Both use the installed mpv and its video drivers.

For a **dedicated player** instead, run `bash install.sh --source .` in a trusted checkout. This installs the system service without downloading a prebuilt binary.

The automatic installer takes this build path when no binary is published for the installed architecture. It downloads the matching source tag, or the same version from `main` if there is no tag yet. It uses a temporary minimal Rust toolchain from rustup.rs if needed. Compilation runs as your normal user, one job at a time. Allow several GB of free space. A failed transfer or checksum mismatch stops installation rather than switching to a build.

## Network access

LineUp uses HTTP without authentication. **Use one trusted private network.** Anyone with access can change settings, control the player, download cached media, see personal photos and read camera credentials. Do not expose it to the internet. Restrict incoming connections in the firewall to trusted devices, including on routed networks.

- **Dedicated computer:** `install.sh --lan 192.168.1.20` uses that local address on port 8080. Omitting `--lan` on a new installation allows only local control. Reserve the address in the router so it stays the same after a restart.
- **Desktop:** run `./usr/bin/lineup --listen 192.168.1.20:8080` from the extracted archive or `lineup --listen 192.168.1.20:8080` for an installed executable. Replace the example address. Open the printed address, not `127.0.0.1`, on your phone.
- **Change a system service:** set `LINEUP_LISTEN=192.168.1.20:8080` in `/etc/lineup/lineup.conf` and run `sudo systemctl restart lineup.service`. Create the directory and file if missing. The desktop user service reads `~/.config/lineup/lineup.conf` instead.

Linux uses the configured port. Android remembers its last working port and otherwise tries 8080–8099 before asking the system for a free port. The name beside LineUp identifies the player, not the browser. It prefers a configured name or a LAN DNS name and falls back to the local hostname, device name, model or IP address. Hover over the name for more details. A name shown here does not change the controller address.

On **Android**, you can replace the IP in the displayed address with the TV’s LAN DNS name if the network maps the IP to that name and the name back to the same IP. Keep the port number. A TV nickname is not a DNS name.

On **Linux**, the IP, local hostname, `hostname.local` and matching names in `/etc/hosts` work when the client can resolve them. For a name known only to your router, set `LINEUP_HOST=player.home.arpa` or `--host player.home.arpa` and restart. This changes the advertised name, not the listening address. For systemd-resolved, the optional `/usr/share/lineup/lineup.dnssd` can be installed in `/etc/systemd/dnssd/` on a trusted network with mDNS enabled. Match its port to the controller.

## Troubleshooting

| Problem | First check |
| --- | --- |
| The phone cannot open LineUp | Use the full `http://` address and port shown by the player. Check the phone is on the same network, not guest Wi-Fi or mobile data. An address starting with `127.` works only on the player. |
| The TV is blank | On Android, open LineUp from the launcher. On Linux, select the correct HDMI input, stop other players using the display and check **Hardware** in the browser. |
| No sound | Check mute and volume on the device and in LineUp. On Linux, **Settings → Audio output** shows the active output. Automatic prefers HDMI. |
| Music plays without video | Select video mode. On Linux, **Auto** may select audio until you stop playback and run **Hardware → Test playback** with the TV on. |
| YouTube is not ready | Check internet access. On Linux, check the tool status in **Hardware**. On Android, check for an updated APK. |
| YouTube requests sign-in | Fully cached copies can still play. Try later or use **Watch on YouTube** in the browser. LineUp does not use browser cookies. |
| The TV remote does not respond | On Android, bring LineUp to the foreground. On Linux, enable HDMI-CEC, select the player input and check the last key in **Settings**. Some TVs keep volume or channel keys for themselves. |
| The Linux service did not start | Run `systemctl status lineup.service` and `journalctl -u lineup -u lineup-update -b`. Check for a port already in use, missing mpv or device permissions. |

## Interface languages

English is the default. French, Spanish, Slovak, Czech, Polish, Ukrainian, Hungarian and German are also available.

- **Browser:** select the globe in the top bar. The controller reloads in the chosen language. The choice is saved in this browser.
- **TV:** open **TV screen → TV language** in the controller, or use the remote to highlight the globe on the TV and press **OK** to cycle through languages. The TV remembers the choice for everyone.

Neither control changes audio or subtitles. Those preferences are under **Settings → YouTube languages**.

## Playback and playlists

LineUp starts with one empty playlist, **Queue**. You can rename or delete it like any other playlist. Deleting the last list creates a new empty one. Open a playlist by name to browse it without changing playback. Select the play symbol on its thumbnail to start or resume it. A colored bracket marks the current list and clip; a muted bracket shows where another list will resume.

- **Add a link:** paste it on **Playback** or **Playlists**. Both tabs use the same open list. Play immediately, insert after the current or last clip, or append at the end. With no previous clip, insertion appends.
- **Import a YouTube playlist:** if the link includes a clip, the first row is just that clip. On the playlist row, create a new list or append all clips to the open one. Neither starts playback. New lists use **Channel - Playlist title** when YouTube provides both names.
- **Change the order:** drag clips with the search filter cleared. Drag to another list to copy, or hold Alt to move. On a touchscreen use the selection and destination controls. Shuffle changes the visible order once. Each list has its own repeat setting and optional reshuffle after a pass. A repeat limit of 2 means two more passes; 0 means no limit when repeat is enabled.
- **Select and remove:** click a clip, Ctrl/Command-click to toggle, Shift-click for a range, or Ctrl/Command+A for all visible clips. Delete removes the focused selection. Confirm bulk removal, playlist deletion, clearing a list or resetting play counts with the check mark. Cancel with the cross or Escape. Clearing or deleting the active playlist stops playback.
- **Undo:** open the latest message in the top bar. Select a change to undo it and all newer changes highlighted with it. Muted changes can be redone until the next edit. Ctrl/Command+Z undoes one change; Ctrl/Command+Shift+Z or Ctrl+Y redoes it. Changes, seeks and volume are shared. History resets on restart. Clip selections stay in your browser.
- **Previous and Next:** Switch clips without losing your place. Returning to a clip resumes it. Previous never rewinds the current clip. The on-screen controls wrap around the playlist.
- **Stop and resume:** Stop saves the clip’s position. Play continues from there. Use Rewind to return to the beginning. Rewinding a different clip clears its saved position without starting it. Live streams always reopen at the live edge.
- **YouTube quality:** choose **Resolution** (default) or **Frame rate** in **Playback** or **Settings**. If the player can handle 4K at 30 fps or 1080p at 60 fps, **Frame rate** selects 1080p60. It still selects 4K60 when available and supported. The choice applies to everyone using this player.
- **Tracks:** select audio or subtitles in **Now playing**. The player remembers these choices for everyone. Edit the order under **Settings → YouTube languages**. Without a match, LineUp uses the default audio and leaves subtitles off. Switching subtitles off preserves the language list.
- **SponsorBlock:** hover over a colored segment or open the segment list. Muted segments play normally. Disabling all skip categories keeps the markers. Requests use the first five hexadecimal characters of the video ID’s SHA-256 hash.
- **Clip details:** the upload date links to YouTube. Selecting **?** sends the video ID to [Return YouTube Dislike](https://returnyoutubedislike.com/) for an unofficial estimate.
- **Display:** the toolbar theme applies to this browser. The theme by **TV preview** applies to the TV. The connected count opens **Clients**, which lists browser tabs, not verified identities.

### Cache and downloads

The storage icon shows how much of a clip is cached for the selected playback mode. Audio can be complete while video is missing. Fully cached clips can replay without YouTube unless the source requires revalidation. A compatible local audio track may replace an unavailable preference. Partial clips generally need internet access. LineUp can fill gaps after playback. Clearing the cache or running low on space can remove copies.

- **One clip:** use the download button beside the clip for the best complete copy. If video is saved, a second button downloads just the audio. If only audio is complete, you can still download it.
- **Several clips:** in **Playlists**, select the clips, open the playlist’s download options and choose the selection instead of the whole playlist. Download the media ZIP or the audio-only ZIP. Extract it and open `LineUp.m3u8` to play the files in playlist order.

Downloads use the same complete local files as offline playback, even after the original stream link expires. Incomplete tracks, media that needs revalidation, live streams and Immich items are omitted. LineUp joins separate tracks into a seekable `.mkv` and keeps the original audio codec, not necessarily MP3. Joining tracks or extracting audio needs FFmpeg and temporary space for one clip.

JSON and M3U8 exports transfer links rather than media files. **These exports include saved stream passwords and tokens in plain text.**

## TV remote

**Android:** open LineUp and press **Back** to show the controls. Android forwards remote keys while the app is in the foreground. Use **Home** to leave the app. TV power and HDMI input selection remain under Android’s control.

**Linux:** enable HDMI-CEC on the TV and select LineUp’s input. The driver must expose `/dev/cec*`. Reconnect a USB adapter after installing device rules. Use `--no-cec` if another application manages it.

These buttons control clip playback. For slideshow navigation, see [Immich photos and videos](#immich-photos-and-videos).

| Button | Action |
| --- | --- |
| Back | Show hidden controls without interrupting playback. Back again returns or closes. |
| Left / Right, OK | Move between controls and activate one. Select audio or subtitles repeatedly to cycle tracks. |
| Down | Browse clips. Press Right for playlists, then Up or Down and OK to select. Browsing alone does not start a clip. |
| Up in audio mode | Browse saved scenes with Left / Right. Press OK to seek or Down to return. |
| Up to the progress line (Android) | From the top row of controls or scenes, press Up, then Left / Right to seek by ten seconds. |
| Channel Up / Down | Preview the next or previous clip. It starts after two seconds. OK starts now; Back cancels. |
| Power in LineUp (Linux with CEC) | Pause and put the TV in standby. The computer stays on. Use **Wake TV** in the browser or the remote to return. |

The number beside the people icon on the welcome screen counts connected browser tabs. On a shared network, select the QR symbol to connect another phone.

The line at the top shows played sections in red and upcoming sections in black. SponsorBlock colors match the browser and are muted ahead of playback. On Android touchscreens, show the controls and tap on or just below the line to seek.

During video playback, the title appears below the line. The lower panel shows the stream resolution, frame rate, HDR or SDR, audio and subtitles when known. These describe the stream, not the TV’s picture mode. Video controls hide automatically. In audio mode, scenes share the replay cache.

For YouTube, open **Video quality** to favor resolution or frame rate, or choose a resolution limit. On Android, **Dynamic range** switches between automatic HDR selection and SDR without changing the resolution preference.

### Linux TV power and previews

By default, pressing Play for a clip or presentation asks the TV to wake and select LineUp’s HDMI input. To leave the TV alone, turn off **Settings → Playback & display → Wake TV and switch input on Play**. Some TVs need a separate wake setting or manual input selection.

If the TV reports standby or disconnects, LineUp pauses. When the TV wakes, LineUp requests its HDMI input before resuming interrupted playback. A manual pause or stop cancels automatic return.

For automatic standby, open **Settings → Playback & display** and set the standby delay. The timer only counts idle or paused time. Playback, slideshows and control input keep the TV awake; polling for status or pictures does not. Dimming is separate.

**TV screen** includes a remote and a still image, not a video feed. Visible browsers refresh about every ten seconds. Pause automatic updates or refresh manually for a full-resolution image. Capture shows LineUp only, not the desktop. On some outputs mpv has no idle or audio-only frame to capture. Do not grant extra privileges for screenshots.

## Live cameras and broadcasts

For a **YouTube live broadcast**, paste the watch or share link and select **Play now**. LineUp joins an ongoing public broadcast at the live edge when YouTube offers a compatible HLS stream. There is no saved position or download. If YouTube later publishes a recording, reopen the same link to play it as a regular clip.

For a **camera**, paste a media URL, not its administration page. Name the feed, then play it or add it to the open list. Saving a URL does not contact the camera.

| Source | Example |
| --- | --- |
| RTSP over TCP | `rtsp://camera.lan:554/Streaming/Channels/102/` |
| HTTP motion JPEG or MPEG-TS | `http://camera.lan:8080/video` |
| HTTPS live HLS | `https://camera.example/live/index.m3u8` |
| Tvheadend HTSP | `htsp://tv.lan:9982/channel/123` |

For HTSP, use the numeric channel **ID**, not the channel number. Allow ticket access and the server’s HTTP streaming port (default 9981). HTTP redirects, external HLS origins, loopback and reserved addresses are unsupported. HTTPS needs a trusted certificate.

For ONVIF cameras, select **Discover cameras** beside the link field. Choose trusted cameras or enter a known private IPv4 address if discovery cannot cross your router. Enter viewer credentials if required, select **Load profiles**, review the previews and add the chosen streams. Discovery uses local IPv4 multicast; profile requests use ONVIF Media1 on port 80. The stream editor also offers profiles for saved local RTSP cameras.

**Use a read-only viewer account.** Anyone with controller access can view or export saved stream credentials. LineUp stores them unencrypted. Encode special characters in URLs and keep JSON and M3U8 exports private.

Live streams have no recording or saved position. Pause holds the picture; Play reconnects to the live stream. For a camera without sound, select video mode. If video exceeds the device’s limits, choose a lower-resolution stream. **Not live** indicates periodic pictures, with live audio where available. The default is 15 seconds; set 5–300 seconds in the editor. Refresh takes a new picture even while paused. Stopping clears snapshots.

LineUp tries ONVIF JPEG snapshots for oversized local RTSP feeds, then FFmpeg keyframes. If a camera requires a private snapshot token, create `camera-snapshots.json` in the player’s data folder, readable only by the player (mode `0600`). Map the exact ONVIF URL to one with the same host, path and channel, then restart. Replace expired tokens manually. These overrides are not exported.

```json
{
  "http://192.168.1.20/jpeg?channel=1": "http://192.168.1.20/jpeg?channel=1&token=example"
}
```

## Immich photos and videos

1. Share only the intended albums with a dedicated Immich viewer account. Create an API key with `album.read`, `asset.read` and `asset.view`. Anyone who can reach LineUp can change which of that account’s albums are shown.
2. In **Settings → Immich photos & videos**, enter the server address (for example `https://photos.example.org`) and key. Test the connection and connect. Use the server itself, not a redirect or share link. LineUp supports Immich 2, 3 and 4 album APIs.
3. In **Photos → Share albums**, choose which albums are available in LineUp. Open a cover to browse the album. Select **Play or resume album** to continue where you left off, or click a photo to start there.

**To play several albums**, use **+** on each cover. Numbers show the order; select a number to remove that album from the presentation. Choose **Play selection** to start without saving. **Review selection** lets you reorder the albums or mix in individual photos and videos. **Play just this album** leaves the selection intact.

Albums play from oldest to newest by default. Change the default in **Settings** or choose a different order for one album in **Photos**. The default layout fills the screen and pans slowly across the picture. Choose **Full photo** to see the entire image without cropping.

While presenting, use **Photos → Now on TV** or **Playback → TV preview** to change how videos play. **Play with sound** pauses background music for each video. **Play muted** keeps the music playing. Choose **Next video** to go straight to a clip. You can also show video stills or skip videos. Changes take effect on the TV without saving. For older devices, enable compatible H.264/AAC copies on Immich.

**Play music** starts the active playlist as background audio. **Stop music** leaves the slideshow running.

For quiet recordings, turn on **Settings → Playback & display → Boost quiet audio in slideshow videos**. This raises quiet sounds, including background noise, without changing your music volume or the original files.

To reuse the selection, check the name, layout, timing, video and music options, then select **Save presentation**. Saving does not interrupt the TV.

In the browser’s detail view, Left and Right browse photos and Escape closes the view without changing the TV.

On the remote, Left and Right show the controls if hidden and move focus between Photos, Music (if available), Language and TV power (if supported), wrapping at either end. Up goes to the previous slide and Down goes to the next, even with the controls open. Manual slide navigation wraps even when automatic repeat is off. OK or Back shows hidden controls without changing playback; once they’re open, OK activates the highlighted control and Back hides the controls. Stop ends the slideshow.

LineUp uses presentation previews, not full-resolution originals. It converts supported SDR profiles to sRGB and tone-maps previews tagged with PQ or HLG in their RGB ICC profile for SDR displays. Offline albums share the cache limit. Finish the download before disconnecting the server. Disconnecting the account in LineUp removes private local data, not originals. Exported presentations refer to albums or specific assets by ID. The receiving player needs access to them.

The key stays on the player after setup. The browser sends it over HTTP, even if the Immich server uses HTTPS. Use a trusted connection.

## Kodi and Enigma2 remotes

Use the controller’s address and HTTP port. Leave the username and password blank. These interfaces also expose playback and TV pictures without authentication. Saved playlist shortcuts expose YouTube clips, not private Immich assets or cameras.

- **Kodi:** open **Videos → Files → LineUp Playlists**. Choose a list to resume or select a clip. `/jsonrpc` accepts HTTP and WebSocket. Use `Files.GetSources` with `media: "video"`, `Files.GetDirectory` and `Player.Open` with a returned `file` or a YouTube link. YouTube add-on play links are supported, not arbitrary local files or camera links.
- **Home Assistant with Kodi:** use **Music → Albums** in the media browser. Albums represent playlists and songs represent clips. Clearing the temporary music selection does not delete playlists.
- **Enigma2 / OpenWebif:** browse lists as bouquets and clips as services. **Playlist shortcuts** resumes whole lists. In Home Assistant, set **Source bouquet** and reload after adding lists if needed. XML `/web/` and JSON `/api/` support playback and navigation, not recording or tuning. Send YouTube links with `mediaplayerplay`.

### Kodi ports and artwork

On **Android**, use the IP address shown on the TV. LineUp listens for Kodi on HTTP **8080** (including artwork) and WebSocket/TCP **9090** when available. Enigma2 uses the **controller port** shown on the TV. Android TV reports screen power, but cannot switch the TV on or off.

If Kodi is installed on the same device, the two apps cannot both own the same ports. To target LineUp specifically, set **both** the HTTP and WebSocket ports in the Kodi client to LineUp’s controller port, for example `8081`. If Home Assistant shows **Off** while LineUp is playing, check the WebSocket port and reload the integration.

On **Linux**, if the browser uses a different port, Kodi clients can keep HTTP 8080 and notifications on 9090:

```sh
lineup --listen 192.168.1.20:18739 --kodi-http-port 8080 --kodi-port 9090
```

For a service, use `LINEUP_KODI_HTTP_PORT=8080` and `LINEUP_KODI_PORT=9090`. Both use the controller IP. The extra HTTP port serves only `/jsonrpc` and `/image/`. If LineUp already uses 8080, it does not need another HTTP port.

During playback `Player.GetItem` returns the TV picture in `thumbnail` and `art.thumb`. Fetch the encoded `image://` identifier via `/image/` over HTTP. If Home Assistant’s **Media control** card has controls but no image, check its **HTTP port**, not just the WebSocket port. Check `entity_picture` in **Developer Tools → States**. There is no separate Kodi screenshot switch.

For a regularly refreshed still including overlays, request `/grab?format=jpg&r=720&mode=all` on the **controller** port about every ten seconds. Omit `r` for full size; PNG is also available. A `HEAD` request checks for a display. No display returns HTTP 409.

### TV power commands

Power control requires Linux with HDMI-CEC. Android can report the TV’s power state but cannot change it.

- **Enigma2:** `GET /api/powerstate` reads status. Append `?newstate=5` for standby, `?newstate=4` to wake or `?newstate=0` to toggle. Use `/web/powerstate` for XML. Choose standby, not deep standby.
- **Kodi:** `System.Suspend` and `System.Shutdown` request TV standby, not computer shutdown. `Addons.ExecuteAddon` accepts `{"addonid":"script.json-cec","params":{"command":"activate"}}` to wake, or `standby` or `toggle`. No add-on is executed. Use [Home Assistant’s Kodi triggers](https://www.home-assistant.io/integrations/kodi/#turning-kodi-onoff-media-player-action) with `kodi.call_method`. Stopping playback first prevents automatic resume.
- **LineUp extensions:** `LineUp.SetTVPower` accepts `{"action":"standby"}` or `{"action":"wake"}`. Poll `LineUp.GetTVPower` for `power` and `power_error`. The request may finish before the TV switches.

## Administration

### System service

These service, desktop and hardware setup instructions are for Linux. For Android, see [app installation and updates](ANDROID.md#download-and-install).

`sudo systemctl stop lineup.service` stops playback and the controller. `sudo systemctl start lineup.service` starts them. Use `sudo systemctl disable --now lineup.service lineup-update.timer` before switching to a desktop player. System installations run as `lineup`, with the library in `/var/lib/lineup`, temporary media in `/var/cache/lineup` and sockets in `/run/lineup`. Install additional fonts system-wide, not in a personal home directory.

The separate `lineup-update` account manages `/var/lib/lineup-tools`. The player cannot replace those tools. The updater runs at boot and on a timer. Use `/etc/lineup/update.conf` for `LINEUP_YTDLP_CHANNEL=stable` or a `LINEUP_YTDLP_PIN` version. To restore the previous verified tools:

```sh
sudo systemctl stop lineup-update.timer lineup-update.service
sudo -u lineup-update /usr/bin/lineup --tools /var/lib/lineup-tools rollback
sudo systemctl start lineup-update.timer
```

Personal installations use `~/.local/share/lineup` for data and tools, `~/.cache/lineup` for cache and `$XDG_RUNTIME_DIR/lineup` or the data folder for sockets. XDG overrides apply. See `lineup --help` for paths. Use `lineup probe` for hardware information, `lineup update --force` for an immediate tool check and `lineup rollback` for the previous version. `--no-update` leaves updates to an external process.

### Desktop autostart

For a Cargo installation, run these commands from the source folder in your desktop session:

```sh
mkdir -p ~/.config/systemd/user
sed 's|^ExecStart=/usr/bin/lineup$|ExecStart=%h/.cargo/bin/lineup|' \
  packaging/systemd/lineup-desktop.service > ~/.config/systemd/user/lineup-desktop.service
systemctl --user daemon-reload
systemctl --user import-environment WAYLAND_DISPLAY DISPLAY XAUTHORITY
systemctl --user enable --now lineup-desktop.service
```

A system package already includes the user unit. Disable the system player first, then use the last two commands. If your desktop does not manage `graphical-session.target`, add `lineup` to its startup settings instead.

### Playback and acceleration

**Hardware** distinguishes GPU rendering from hardware decoding. A successful local H.264 decoder check can enable up to 720p30 without testing the display. Run the full playback test for higher limits or after changing drivers. Auto applies the measured limits to fresh and cached streams. A 60 Hz display does not guarantee 60 fps decoding.

If the H.264 hardware decoder fails to start, LineUp retries once. On the same setup, a temporary startup failure can leave the previous verified recommendation in place. A measured performance failure can lower it. Open the test history in **Hardware** to compare the last six runs, including retries, software fallback and dropped frames.

On a new dedicated player the installer runs a silent check as the service user before starting LineUp. To repeat it, run `lineup --verify-playback` as the playback user with the player stopped. It checks H.264 decoding, the display path, HDMI audio and CEC without playing sound or switching the TV input. Access to an output does not prove that the TV displays the picture, plays sound or forwards remote buttons. Use **Hardware → Test playback** with the TV on to measure actual playback.

#### Raspberry Pi 3 on Arch Linux ARM

Use a current 64-bit system. After a kernel update, reboot into the installed kernel before installing acceleration. On a dedicated Pi 3 the [installer](README.md#install-on-linux) asks before adding these optional packages:

- [mpv-drm-yu12](https://github.com/pbasista/mpv-drm-yu12) provides direct YUV output and hardware-assisted photo panning. It does not replace system mpv. LineUp selects it automatically outside desktop sessions. To use stock mpv, set `LINEUP_MPV=/usr/bin/mpv` in `/etc/lineup/lineup.conf` and restart LineUp.
- [bcm2835-codec-dkms](https://github.com/pbasista/bcm2835-codec-dkms) provides the H.264 decoder for the upstream `linux-aarch64` kernel when the native driver is absent. It uses a matching prebuilt module when possible. DKMS needs the matching kernel headers for installation and rebuilds on updates. Check `dkms status` and `systemctl status bcm2835-codec.service` if the decoder disappears after an update.

Use `--pi-acceleration yes` for an unattended opt-in or `--pi-acceleration no` to skip the packages. Without a terminal the default is to skip them. Manual, staging and dependencies-only installations do not install them. If a package is unavailable, the base installation can continue. The installer does not change clocks, memory reservations or boot files.

With VC4 and the BCM2835 decoder, direct HDMI prefers progressive 60 Hz, then 59.94 Hz. The 1080p60 test runs for 24 seconds. If the picture freezes, check **Hardware → CPU & power** for recent low voltage and reduced speed. A past alert does not indicate current throttling. A systemd `CPUQuota` can also delay frames; consider `CPUWeight` on a shared device.

#### Picture and startup diagnostics

If blacks look gray, check the TV’s HDMI range setting. Try Auto first. A screenshot cannot show processing performed by the TV.

LineUp can preload the next clip, a pasted clip or a highlighted selection before playback. Predictions use up to 2 MiB of video and 1 MiB of audio each in memory. The managed yt-dlp worker exits after ten idle minutes or sooner under memory pressure. A custom `LINEUP_YTDLP` uses separate processes. Sign-in or rate limits pause background lookups for two minutes; this does not remove a restriction. For startup timings, set `LINEUP_PROFILE=1`, restart and use `journalctl -u lineup.service -f -g lineup_profile`. Timings overlap. Remove the setting and restart after diagnosis.

### Packages and releases

From the source folder, `cargo build --release --locked` produces `target/release/lineup`. To package a native Debian build, run `sh packaging/debian/build.sh target/release/lineup aarch64 lineup.deb` with the matching architecture and install with `sudo apt install ./lineup.deb`. For Arch, put a verified `lineup-0.2.1.tar.gz` source archive containing `lineup-0.2.1/` beside `packaging/arch/PKGBUILD`. Run `makepkg -si` there, then `sudo systemctl enable --now lineup.service lineup-update.timer`.

The [Linux and Android workflow](https://github.com/pbasista/lineup/actions/workflows/linux.yml) publishes three static Linux archives, one signed Android APK for both ARM architectures and a shared `SHA256SUMS`. Before pushing a matching version tag such as `v0.2.1`, [configure Android signing](ANDROID.md#distribution-checks). A signing failure prevents publication of all four downloads. Untagged builds provide test artifacts, not signed releases.

Use media only as authorized. SponsorBlock data has a separate [API and data license](https://github.com/ajayyy/SponsorBlock/wiki/Database-and-API-License). Distribute binaries with corresponding source or a link to it. See [LICENSE](LICENSE).

### Updating translations

Use English source text in `t('Play')` in the controller or `lang.tr("Play")` on the TV. Use `mark` for a key stored in a table, `context|text` to disambiguate meanings, named fields such as `{title}` for values, and `n` or `lang.plural` for integer counts. Keep user titles and command IDs outside translations.

Run `python3 scripts/locales.py --sync` to update `web/locales/*.json`. Fill in the blank entries; `python3 scripts/locales.py --missing sk` shows source contexts and English plurals for Slovak. Run `python3 scripts/locales.py` to check all languages for missing or obsolete messages, duplicate keys, plural forms and placeholders. Both interfaces use the same catalogs. No translation service or frontend build is required.

### Refresh the screenshots

The script imports the three example playlists into a temporary library, mutes playback and seeks to 1:23. The default is J.Fla’s cover of “2002” in audio mode. Add `--video` for full-screen video with controls using her cover of “Girls Like You”. Use `--title` and `--position` to change the clip and time in seconds.

Each run updates `screenshots/controller.png` and the selected device image only after both captures succeed. Run the view you want featured in the browser screenshot last. Use `--output DIR` for a trial run.

Install Chromium once with [uv](https://docs.astral.sh/uv/): `uvx --from playwright==1.66.0 playwright install chromium --only-shell`.

**Linux** (`tv.jpg`, `tv-video.jpg`): stop the service using the display first. From the source folder run `cargo build --release --locked`, then `uv run scripts/screenshots.py` and `uv run scripts/screenshots.py --video`. For a remote player add `--ssh user@tv --binary /usr/local/bin/lineup`. Supply `--tools /path/to/lineup/tools` to reuse verified tools on the player. Restart your usual service afterwards.

**Android TV** (`android.png`, `android-video.png`): use an awake device on the same trusted network with USB or network debugging authorized. Follow the [Android build prerequisites](ANDROID.md#build-and-install) and replace `SERIAL` with the device shown by `adb devices`:

```sh
android/build.sh --screenshots
uv run scripts/screenshots.py --android SERIAL
uv run scripts/screenshots.py --android SERIAL --video
```

The script installs a separate capture app, brings it to the foreground and removes it afterwards. It does not replace your normal LineUp installation. Only this build disables tunneled video so Android can capture the picture. Stop other playback first and leave the remote alone during capture.

To use your own copy on Android, add `--media-file /path/to/u9BVsezZM-8.m4a` for audio or `--media-file /path/to/V-3QdZX4SzU.mp4` with `--video`. The filename must match the selected YouTube video ID. Playlist metadata and artwork still need network access.

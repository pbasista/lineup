"""Capture the real Android TV player from a disposable, isolated install."""

from contextlib import contextmanager
from ipaddress import IPv4Address
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlencode
from zipfile import ZipFile

import scene


PACKAGE = "org.lineup.screenshots"
ACTIVITY = f"{PACKAGE}/org.lineup.tv.PlayerActivity"
CUE_LEAD = 4
SETTINGS = {"volume": 0, "tv_theme": "dark", "tv_language": "en",
            "scenes": "auto", "categories": [], "dim_seconds": 0}


def _adb_argv(serial, *args):
    if not serial:
        raise ValueError("An explicit adb device serial is required")
    return ["adb", "-s", serial, *args]


def _adb(serial, *args, stdin=subprocess.DEVNULL, timeout=15):
    result = subprocess.run(_adb_argv(serial, *args), stdin=stdin, capture_output=True,
                            timeout=timeout, text=True, errors="replace")
    if result.returncode:
        detail = result.stderr.strip() or result.stdout.strip()
        raise RuntimeError(f"adb {args[0]} failed on {serial}: {detail or result.returncode}")
    return result.stdout.strip()


def _shell(serial, *args, **kwargs):
    # adb joins arguments before handing them off to the device shell.
    return _adb(serial, "shell", "-T", shlex.join(args), **kwargs)


def _media_id(media_file):
    if media_file is None:
        return None
    if not re.fullmatch(r"[A-Za-z0-9_-]{11}\.(m4a|mp4)", media_file.name) or not media_file.is_file():
        raise ValueError("Supply a local file named <video-id>.m4a or <video-id>.mp4")
    return media_file.stem


def _controller(serial):
    deadline = time.monotonic() + 60
    detail = "no controller address published by the screenshot app"
    while time.monotonic() < deadline:
        pid = _shell(serial, "sh", "-c", f"pidof {PACKAGE} || true")
        if pid.isdecimal():
            log = _shell(serial, "logcat", "-d", f"--pid={pid}", "-s", "LineUp:I")
            urls = re.findall(r"\bController (http://([0-9.]+):([0-9]{1,5}))/", log)
            if urls:
                url, ip, port = urls[-1]
                # A PID can be reused. Require the port recorded in the new
                # package's private data, not just a matching line in logcat.
                owned_port = _shell(serial, "run-as", PACKAGE, "sh", "-c",
                                    "if [ -f files/controller-port ]; then cat files/controller-port; fi")
                if owned_port != port:
                    detail = "the screenshot app has not published its current controller port"
                elif IPv4Address(ip).is_loopback:
                    detail = "the Android controller is bound to loopback; connect the TV to the LAN"
                else:
                    try:
                        snapshot = scene.state(url)
                    except RuntimeError as err:
                        detail = str(err)
                    else:
                        if snapshot.get("device", {}).get("android") is True and "player" in snapshot:
                            return url
                        detail = f"{url} has not published an Android player snapshot"
        time.sleep(0.5)
    raise RuntimeError(f"Android screenshot controller not ready on {serial}: {detail}")


@contextmanager
def android_player(serial, apk, media_file=None):
    """Install the screenshot APK on serial, yield its LAN origin, then uninstall it."""
    apk = Path(apk).resolve(strict=True)
    media_file = Path(media_file) if media_file is not None else None
    _media_id(media_file)
    # aapt2 puts the app ID into the compiled manifest's string pool. Reject
    # a normal LineUp APK before contacting the installer, including on Oreo
    # where PackageManager has no --pkg or -R option.
    with ZipFile(apk) as archive:
        manifest = archive.read("AndroidManifest.xml")
    if not any((PACKAGE + "\0").encode(enc) in manifest for enc in ("utf-16le", "utf-8")):
        raise ValueError("Expected the dedicated APK from android/build.sh --screenshots")
    packages = _shell(serial, "pm", "list", "packages", "-u", PACKAGE)
    if f"package:{PACKAGE}" in packages.splitlines():
        raise RuntimeError(f"Refusing to replace existing {PACKAGE} on {serial}")
    owned = False
    try:
        # Oreo refuses replacement by default; newer versions need -R. Stream
        # directly so the host adb client cannot add a replacement flag.
        sdk = int(_shell(serial, "getprop", "ro.build.version.sdk"))
        flags = ["-R", "--pkg", PACKAGE] if sdk >= 28 else []
        with apk.open("rb") as data:
            installed = _shell(serial, "cmd", "package", "install", *flags, "-S",
                               str(apk.stat().st_size), stdin=data, timeout=120)
        if "Success" not in installed.splitlines():
            raise RuntimeError(f"Screenshot APK installation did not succeed: {installed}")
        owned = True
        if media_file is not None:
            _shell(serial, "run-as", PACKAGE, "mkdir", "-p", "files/screenshots")
            with media_file.open("rb") as stream:
                _shell(serial, "run-as", PACKAGE, "sh", "-c", 'cat > "$1"', "sh",
                       f"files/screenshots/{media_file.name}", stdin=stream, timeout=120)
        launched = _shell(serial, "am", "start", "-W", "-n", ACTIVITY, timeout=60)
        if "Status: ok" not in launched.splitlines():
            raise RuntimeError(f"Could not launch the Android screenshot player: {launched}")
        yield _controller(serial)
    finally:
        if owned:
            failed = sys.exc_info()[0] is not None
            try:
                removed = _adb(serial, "uninstall", PACKAGE, timeout=60)
                if removed != "Success":
                    raise RuntimeError(f"Could not uninstall {PACKAGE}: {removed}")
            except (OSError, RuntimeError, subprocess.TimeoutExpired) as err:
                if not failed:
                    raise
                print(f"Android screenshot cleanup failed on {serial}: {err}", file=sys.stderr)


def _status_path(snapshot):
    # Android omits all playlist bodies when the client already has this revision.
    return "/api/state?" + urlencode({"library": snapshot["library"]})


def _player(snapshot, key, mode):
    player, notice = scene._playback(snapshot, key)
    if snapshot["settings"]["mode"] != mode or any(
            snapshot["settings"][setting] != value for setting, value in SETTINGS.items()):
        raise RuntimeError("Android screenshot playback settings changed")
    if notice:
        raise RuntimeError(f"Android screenshot playback failed: {notice}")
    return player


def _validate_position(position):
    if type(position) is not int or position < 0:
        raise ValueError("Android capture position must be a nonnegative whole second")


def prepare(url, playlists, title, position, mode, media_file=None) -> str:
    """Import the real playlists and leave the selected clip paused just before position."""
    _validate_position(position)
    local_id = _media_id(Path(media_file) if media_file is not None else None)
    initial, playlist, item = scene._import_scene(url, playlists, title, android=True)
    if local_id is not None and local_id != item["id"]:
        raise ValueError(f"Local file is for {local_id}, but selected {item['title']!r} ({item['id']})")
    scene.command(url, "playlist_delete", key=initial)
    # Audio controls stay visible by default. Disable this install's idle protector
    # rather than pressing Back, which would dismiss the already-visible controls.
    scene.command(url, "settings", patch={**SETTINGS, "mode": mode})
    key = item["key"]
    scene.command(url, "playlist_play", playlist=playlist["key"], key=key, restart=True)
    print(f"Selected {item['title']!r} ({item['id']}); waiting for Android playback", flush=True)
    path = _status_path(scene.state(url))
    for snapshot in scene._poll(url, 120, 0.25, path=path):
        player = _player(snapshot, key, mode)
        if player["status"] == "playing" and player["duration"] > 0:
            break
    else:
        raise RuntimeError("Android playback did not start")
    if position >= player["duration"]:
        raise ValueError(f"Capture position must precede the end at {player['duration']:g}s")

    cue = _cue_position(position)
    scene.command(url, "pause")
    scene.command(url, "seek", key=key, position=cue)
    # The seek receipt echoes the target before Media3 consumes it. Allow a
    # player tick, and require the native renderer to be paused and not loading.
    time.sleep(1)
    for snapshot in scene._poll(url, 30, 0.25, path=path):
        player = _player(snapshot, key, mode)
        if _is_cued(player, position):
            print(f"Cued Android at {player['position']:.2f}s for capture at {position}s", flush=True)
            return key
    raise RuntimeError(f"Android player did not settle at {cue}s")


def _cue_position(position):
    # Offset the cue from the 1 Hz player tick so the target sample normally
    # arrives early in its second, leaving time to sample the display.
    return max(0, position - CUE_LEAD) + (0.3 if position else 0)


def _is_cued(player, position):
    return (player["status"] == "paused" and not player["playing"] and not player["loading"]
            and abs(player["position"] - _cue_position(position)) < 0.25)


def _require_focus(serial):
    windows = _shell(serial, "dumpsys", "window", "windows")
    focus = re.search(r"\bmCurrentFocus=([^\n]+)", windows)
    if not focus or not re.search(rf"\s{re.escape(ACTIVITY)}\}}", focus[1]):
        raise RuntimeError(f"Android screenshot player is not focused on {serial}: "
                           f"{focus[1] if focus else 'no focused window reported'}")


def _screencap(serial, target, verify):
    deadline = time.monotonic() + 15
    with target.open("wb") as png, tempfile.TemporaryFile() as err:
        with subprocess.Popen(_adb_argv(serial, "exec-out", "screencap", "-p"),
                              stdin=subprocess.DEVNULL, stdout=png, stderr=err) as process:
            try:
                # PNG bytes only start arriving after Android has sampled the display.
                # Verify then, not after transferring the entire image over the LAN.
                while target.stat().st_size < 8 and process.poll() is None:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("Timed out waiting for Android screencap")
                    time.sleep(0.015)
                if target.stat().st_size >= 8:
                    verify()
                if process.wait(timeout=max(0, deadline - time.monotonic())):
                    err.seek(0)
                    raise RuntimeError(f"Android screencap failed: {err.read().decode(errors='replace').strip()}")
            finally:
                if process.poll() is None:
                    process.kill()
    with target.open("rb") as png:
        if png.read(8) != b"\x89PNG\r\n\x1a\n" or target.stat().st_size < 45:
            raise RuntimeError("Android screencap did not return a PNG")
        png.seek(-12, 2)
        if png.read() != b"\x00\x00\x00\x00IEND\xaeB`\x82":
            raise RuntimeError("Android screencap returned a truncated PNG")


def capture(serial, url, key, position, output, mode):
    """Resume the cued track and atomically save Android's display at the target second."""
    _validate_position(position)
    _require_focus(serial)
    snapshot = scene.state(url)
    if not _is_cued(_player(snapshot, key, mode), position):
        raise RuntimeError("Android playback is not paused at the prepared capture cue")
    path = _status_path(snapshot)

    def verify():
        player = _player(scene._request(url, path, timeout=3), key, mode)
        if mode == "video" and (not player["video"] or player["tunnel"] or not player["rendered"]):
            raise RuntimeError("No composited Android video frames available")
        if player["status"] != "playing" or not position <= player["position"] < position + 1:
            raise RuntimeError(f"Android playback drifted during capture ({player['position']:.2f}s)")

    output = Path(output)
    output.mkdir(parents=True, exist_ok=True)
    destination = output / ("android-video.png" if mode == "video" else "android.png")
    with tempfile.TemporaryDirectory(dir=output, prefix=".android-capture-") as temp:
        scene.command(url, "resume")
        reveal = mode == "video"
        for snapshot in scene._poll(url, 20, 0.075, path=path):
            player = _player(snapshot, key, mode)
            at = player["position"]
            if reveal and player["status"] == "playing" and at >= position - 2:
                scene.command(url, "remote", key="info")
                reveal = False
            if at >= position + 1:
                raise RuntimeError(f"Android playback missed {position}s ({at:.2f}s)")
            if player["status"] == "playing" and at >= position:
                break
        else:
            raise RuntimeError(f"Android playback did not reach {position}s")
        target = Path(temp) / destination.name
        _screencap(serial, target, verify)
        _require_focus(serial)
        target.replace(destination)
    print(f"Captured Android TV at {at:.2f}s", flush=True)

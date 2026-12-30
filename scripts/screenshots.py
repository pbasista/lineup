# /// script
# requires-python = ">=3.10"
# dependencies = ["playwright==1.66.0"]
# ///
"""Capture the browser controller and a Linux or Android player for the README."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from queue import Queue
import shlex
import socket
import subprocess
import sys
import tempfile
from threading import Thread

from playwright.sync_api import expect, sync_playwright

sys.dont_write_bytecode = True
import scene
import android_capture

ROOT = Path(__file__).resolve().parents[1]

# Keep ownership of the temporary instance on the player host. Closing stdin
# (including a lost SSH session) releases the display and discards the library.
LAUNCH = r'''
set -eu
umask 077
unset LINEUP_HOST LINEUP_KODI_PORT LINEUP_KODI_HTTP_PORT LINEUP_TOOLS
work=$(mktemp -d "${TMPDIR:-/tmp}/lineup-shots.XXXXXXXX")
cleanup() {
    if [ -n "${watcher:-}" ]; then kill "$watcher" 2>/dev/null || :; fi
    if [ -n "${pid:-}" ]; then
        kill "$pid" 2>/dev/null || :
        wait "$pid" 2>/dev/null || :
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
if [ -z "$3" ]; then
    tools=$work/tools
    "$1" --tools "$tools" update </dev/null
else
    tools=$3
fi
LINEUP_CAPTURE_SCENES=1 "$1" --listen "$2" --data "$work/data" --cache "$work/cache" --runtime "$work/run" \
    --tools "$tools" --no-update --no-cec </dev/null &
pid=$!
exec 3<&0
(read -r _ <&3 || :; kill "$pid" 2>/dev/null || :) &
watcher=$!
wait "$pid" || :
pid=
'''


@contextmanager
def player(args):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{sock.getsockname()[1]}"
    url = f"http://{address}"
    binary = args.binary or ("lineup" if args.ssh else str(ROOT / "target/release/lineup"))
    cmd = ["sh", "-c", LAUNCH, "lineup-shots", binary, address, args.tools or ""]
    if args.ssh:
        cmd = ["ssh", "-T", "-S", "none", "-o", "ExitOnForwardFailure=yes",
               "-L", f"{address}:{address}", "--", args.ssh, shlex.join(cmd)]

    # Never point the importer at an arbitrary listener if either bind failed.
    ready = Queue()
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
        def log():
            for line in proc.stderr:
                print(line, end="", file=sys.stderr)
                if line.strip() == f"LineUp is listening at {url}":
                    ready.put(True)
            ready.put(False)

        Thread(target=log, daemon=True).start()
        try:
            if not ready.get(timeout=240):
                raise RuntimeError("LineUp exited before opening its controller")
            yield url
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise


def open_controller(page, url, key):
    page.goto(url)
    current = page.locator('.playback-home [aria-current="true"][data-clip-key]')
    expect(current).to_have_attribute("data-clip-key", key, timeout=30000)
    expect(current).to_be_in_viewport()
    preview = page.get_by_alt_text("Captured TV screen")
    expect(preview).to_be_visible(timeout=20000)
    expect(page.locator('.now .artwork img')).to_be_visible(timeout=20000)
    page.wait_for_function("""() => {
        const box = document.querySelector('.playback-home .clips-list').parentElement.getBoundingClientRect();
        return [...document.querySelectorAll('.playback-home .clips-list img')].every(img => {
            const r = img.getBoundingClientRect();
            return r.bottom <= box.top || r.top >= box.bottom || img.complete;
        });
    }""")
    expect(page.locator('#activity-toggle')).to_be_visible()
    expect(page.locator('#activity-toggle.recent')).not_to_be_visible(timeout=15000)


def capture_controller(page, url, key, position, output, *, linux, mode):
    # Follow the controller's live clock instead of repeatedly downloading
    # the entire library. LineUp only reports Playing once the seek advances.
    preview = page.get_by_alt_text("Captured TV screen")
    refresh = page.locator('.home-tv button[aria-label="Refresh TV preview"]')
    advancing = """at => document.querySelector('.now-top .tag-accent') &&
        document.querySelector('.timeline input').valueAsNumber >= at"""
    if linux and mode == "video":
        page.wait_for_function(advancing, arg=position - 2, timeout=15000)
        scene.show_controls(url)
    page.wait_for_function(advancing, arg=position, timeout=15000)

    # Linux also uses this JPEG as its full-size device screenshot. Android
    # captures the physical display separately, rather than enlarging a preview.
    previous = preview.get_attribute("src")
    with page.expect_response(lambda response: response.url == url + "/api/screen"
                              and response.request.post_data == "{}") as capture_response:
        refresh.click()
    page.mouse.move(0, 0)
    response = capture_response.value
    allowed = {"image/jpeg"} if linux else {"image/jpeg", "image/png"}
    if not response.ok or response.headers.get("content-type", "").split(";")[0] not in allowed:
        raise RuntimeError(f"TV capture failed: {response.status} {response.text()[:200]}")
    # Avoid retry backoff or a full accessibility-tree traversal during the
    # one-second capture window, even with hundreds of tracks on the page.
    at = page.wait_for_function("""old => {
        const img = document.querySelector('.home-tv .screen-frame img');
        if (img && img.src !== old && img.complete && img.naturalWidth)
            return document.querySelector('.timeline input').valueAsNumber;
    }""", arg=previous, timeout=5000).json_value()
    page.screenshot(path=output / "controller.png")
    if linux:
        (output / ("tv-video.jpg" if mode == "video" else "tv.jpg")).write_bytes(response.body())
    snapshot = scene.state(url)
    if (snapshot["current"] != key or snapshot["player"]["status"] != "playing"
            or snapshot["settings"]["mode"] != mode or int(at) != position):
        raise RuntimeError(f"Playback drifted during capture (controller: {at:.2f}s)")
    print(f"Captured {page.locator('.now h2').inner_text()} at {at:.2f}s", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    device = parser.add_mutually_exclusive_group()
    device.add_argument("--ssh", help="OpenSSH destination with access to a Linux display")
    device.add_argument("--android", metavar="SERIAL", help="Android device from adb devices")
    parser.add_argument("--apk", type=Path, help="APK built with android/build.sh --screenshots")
    parser.add_argument("--media-file", type=Path, help="local Android input named VIDEO_ID.m4a or VIDEO_ID.mp4")
    parser.add_argument("--video", action="store_true", help="show full video and playback controls instead of album artwork")
    parser.add_argument("--binary", help="target executable (default: local release build or remote lineup)")
    parser.add_argument("--tools", help="existing LineUp tools directory on target, to skip provisioning")
    parser.add_argument("--playlist", action="append", help="replace the default playlists; repeat in order")
    parser.add_argument("--title", help="title fragment in the last playlist (default: 2002, or Girls Like You for --video)")
    parser.add_argument("--position", type=int, default=83, help="playback time in seconds")
    parser.add_argument("--output", type=Path, default=ROOT / "screenshots")
    args = parser.parse_args()
    mode = "video" if args.video else "audio"
    title = args.title or ("Girls Like You" if args.video else "2002")
    if args.position < 1:
        parser.error("--position must be at least one second")
    if args.android:
        if args.binary or args.tools:
            parser.error("--binary and --tools are Linux options")
        apk = args.apk or ROOT / "target/android/screenshots.apk"
        if not apk.is_file():
            parser.error(f"{apk} not found; run android/build.sh --screenshots first")
        suffix = ".mp4" if args.video else ".m4a"
        if args.media_file and (args.media_file.suffix != suffix or not args.media_file.is_file()):
            parser.error(f"--media-file must be an existing VIDEO_ID{suffix} file for {mode} playback")
        instance = android_capture.android_player(args.android, apk, args.media_file)
    else:
        if args.apk or args.media_file:
            parser.error("--apk and --media-file require --android")
        instance = player(args)
    playlists = args.playlist or scene.PLAYLISTS
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output) as tmp, sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        output = Path(tmp)
        with instance as url:
            if args.android:
                key = android_capture.prepare(url, playlists, title, args.position, mode, args.media_file)
            else:
                key = scene.prepare(url, playlists, title, args.position, video=args.video)
            page = browser.new_page(viewport={"width": 1600, "height": 1000},
                                    color_scheme="dark", locale="en-US")
            open_controller(page, url, key)
            if args.android:
                # ADB can take several seconds to transfer a frame. Keep the
                # Playwright page on this thread and capture both clocks at once.
                with ThreadPoolExecutor(max_workers=1) as worker:
                    tv = worker.submit(android_capture.capture, args.android, url, key, args.position, output, mode)
                    try:
                        capture_controller(page, url, key, args.position, output, linux=False, mode=mode)
                    finally:
                        tv.result()
            else:
                scene.command(url, "play")
                capture_controller(page, url, key, args.position, output, linux=True, mode=mode)
            browser.close()
        for image in output.iterdir():
            image.replace(args.output / image.name)


if __name__ == "__main__":
    main()

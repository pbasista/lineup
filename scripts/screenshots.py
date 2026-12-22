# /// script
# requires-python = ">=3.10"
# dependencies = ["playwright==1.66.0"]
# ///
"""Regenerate the README from an actual LineUp display, locally or over SSH."""

import argparse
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


def capture(page, url, key, position, output):
    page.goto(url)
    current = page.locator('.playback-home [aria-current="true"][data-clip-key]')
    expect(current).to_have_attribute("data-clip-key", key, timeout=30000)
    expect(current).to_be_in_viewport()
    preview = page.get_by_alt_text("Captured TV screen")
    refresh = page.locator('.home-tv button[aria-label="Refresh TV preview"]')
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
    # Follow the controller's live clock instead of repeatedly downloading
    # the entire library. LineUp only reports Playing once the seek advances.
    scene.command(url, "play")
    page.wait_for_function("""at => document.querySelector('.now-top .tag-accent') &&
        document.querySelector('.timeline input').valueAsNumber >= at""", arg=position, timeout=15000)

    # Save the very same JPEG the controller receives, not a crop of its preview.
    previous = preview.get_attribute("src")
    with page.expect_response(url + "/api/screen") as capture_response:
        refresh.click()
    page.mouse.move(0, 0)
    response = capture_response.value
    if not response.ok or response.headers.get("content-type") != "image/jpeg":
        raise RuntimeError(f"TV capture failed: {response.status} {response.text()[:200]}")
    # Avoid retry backoff or a full accessibility-tree traversal during the
    # one-second capture window, even with hundreds of tracks on the page.
    at = page.wait_for_function("""old => {
        const img = document.querySelector('.home-tv .screen-frame img');
        if (img && img.src !== old && img.complete && img.naturalWidth)
            return document.querySelector('.timeline input').valueAsNumber;
    }""", arg=previous, timeout=5000).json_value()
    page.screenshot(path=output / "controller.png")
    (output / "tv.jpg").write_bytes(response.body())
    snapshot = scene.state(url)
    if (snapshot["current"] != key or snapshot["player"]["status"] != "playing"
            or snapshot["settings"]["mode"] != "audio" or int(at) != position):
        raise RuntimeError(f"Playback drifted during capture (controller: {at:.2f}s)")
    print(f"Captured {page.locator('.now h2').inner_text()} at {at:.2f}s", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ssh", help="OpenSSH destination with access to the display")
    parser.add_argument("--binary", help="target executable (default: local release build or remote lineup)")
    parser.add_argument("--tools", help="existing LineUp tools directory on target, to skip provisioning")
    parser.add_argument("--playlist", action="append", help="replace the default playlists; repeat in order")
    parser.add_argument("--title", default="2002", help="title fragment in the last playlist")
    parser.add_argument("--position", type=int, default=83, help="playback time in seconds")
    parser.add_argument("--output", type=Path, default=ROOT / "screenshots")
    args = parser.parse_args()
    if args.position < 1:
        parser.error("--position must be at least one second")
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output) as tmp, sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        with player(args) as url:
            key = scene.prepare(url, args.playlist or scene.PLAYLISTS, args.title, args.position)
            page = browser.new_page(viewport={"width": 1600, "height": 1000},
                                    color_scheme="dark", locale="en-US")
            capture(page, url, key, args.position, Path(tmp))
            browser.close()
        for name in ("tv.jpg", "controller.png"):
            Path(tmp, name).replace(args.output / name)


if __name__ == "__main__":
    main()

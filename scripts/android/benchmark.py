#!/usr/bin/env python3
"""Exercise the debug APK on a dedicated Android TV with two local clips."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import re
import subprocess
import time
import urllib.request


PACKAGE = 'org.lineup.tv'


def shell(*args, stdin=None):
    return subprocess.check_output(['adb', 'shell', '-T', *args], stdin=stdin).decode().strip()


def controller(pid):
    for _ in range(40):
        log = shell('logcat', '-d', f'--pid={pid}', '-s', 'LineUp:I')
        urls = re.findall(r'Controller (http://[0-9.]+:\d+/)', log)
        if urls and not urls[-1].startswith('http://127.'):
            try:
                state = request(urls[-1], 'state')
                clips = state['playlists'][0]['items']
                if len(clips) == 2:
                    return urls[-1], clips
            except OSError:
                pass
        time.sleep(0.5)
    raise SystemExit('Controller not reachable; check the LAN, logcat and the TV screen')


def request(url, path, **command):
    body = json.dumps(command).encode() if command else None
    req = urllib.request.Request(url + 'api/' + path, data=body, headers={'Content-Type': 'application/json'})
    with urllib.request.urlopen(req, timeout=5) as response:
        data = response.read()
        return json.loads(data) if path == 'state' else data


def diagnostics(pid):
    # The tunneled sideband is not part of gfxinfo. Android can also report
    # starvation that the Media3 sink never observes, so check both layers.
    log = shell('logcat', '-d', f'--pid={pid}', '-v', 'epoch', '-s',
                'LineUpPlayback:I', 'AudioTrack:W')
    warnings = 0
    transitions = []
    native = 0
    for line in log.splitlines():
        underrun = 'AudioTrack' in line and 'previous underrun' in line
        warnings += underrun
        if match := re.search(r'\bnativeUnderruns=(\d+)', line):
            native = max(native, int(match[1]))
        if 'auto-transition slot=' in line:
            transitions.append(float(line.split()[0]))
        if underrun or 'LineUpPlayback' in line:
            print(line.strip())
    print(f'{len(transitions)} player transitions, {native} Android underruns, {warnings} AudioTrack warnings')
    # A direct output can briefly starve without AudioTrack counting a restart.
    # AudioFlinger runs in another process; do not attribute other apps' output
    # to this player. Surface coincident warnings separately on a dedicated TV.
    if transitions:
        system = shell('logcat', '-d', '-t', f'{transitions[0] - 1:.3f}', '-v', 'epoch', '-s', 'AudioFlinger:W')
        for line in system.splitlines():
            if 'pause because of UNDERRUN' in line:
                stamp = float(line.split()[0])
                if any(-1 <= stamp - boundary <= .2 for boundary in transitions):
                    print('System audio near transition:', line.strip())
    for line in shell('dumpsys', 'gfxinfo', PACKAGE).splitlines():
        if line.startswith(('Total frames rendered:', 'Janky frames:', '50th percentile:', '95th percentile:')):
            print('UI', line)
    return bool(warnings or native)


def exercise(url, clips, seconds, remote):
    request(url, 'command', op='repeat', repeat='all')
    request(url, 'command', op='play', key=clips[0]['key'], restart=True)
    start = time.monotonic()
    osd, capture = start + 7, start + 8
    counts = {}
    previews = 0
    seen = set()
    last_key = None
    last_event = None
    right = True
    while time.monotonic() - start < seconds:
        now = time.monotonic()
        state = request(url, 'state')
        if state['error']:
            raise SystemExit(state['error'])
        if state['playing']:
            seen.add(state['current'])
            if last_key != state['current']:
                print(f"{now-start:5.1f}s  first playing sample for {state['current']}")
                last_key = state['current']
            for name in ('rendered', 'transitions', 'dropped', 'skipped', 'underruns', 'nativeUnderruns', 'stalls'):
                if name in state:
                    counts[name] = max(counts.get(name, 0), state[name])
            print(f"{now-start:5.1f}s  {state['quality']} {state['video']} HDR={state['hdr']} "
                  f"tunnel={state['tunnel']} at {state['position']:.2f}  {counts}", flush=True)
        if now >= osd and (last_event is None or last_event.done()):
            if last_event is not None:
                last_event.result()
            else:
                focus = shell('dumpsys', 'window', 'windows', '|', 'grep', 'mCurrentFocus', '||', 'true')
                if focus and PACKAGE not in focus:
                    print('TV system overlay has focus. Skipping remote input; OSD performance not measured.')
                    osd = float('inf')
                    continue
                shell('dumpsys', 'gfxinfo', PACKAGE, 'reset')
            # Starting `input` can take seconds on Android 8. Keep HTTP sampling
            # independent, and never queue a backlog of synthetic remote events.
            # Philips intercepts INFO for its own system panel. Move the actual
            # LineUp focus instead, without seeking or activating a control.
            direction = 'KEYCODE_DPAD_RIGHT' if right else 'KEYCODE_DPAD_LEFT'
            last_event = remote.submit(shell, 'input', 'keyevent', direction)
            right = not right
            osd = now + 2
        if now >= capture:
            jpeg = request(url, 'screen.jpg')
            if jpeg.startswith(b'\xff\xd8'):
                previews += 1
            capture = now + 10
        time.sleep(max(0, now + 1 - time.monotonic()))
    if last_event is not None:
        last_event.result()
    print(f'{len(seen)} clips playing, {previews} previews. Media3 counters, not panel measurements.')
    return seen, counts, previews


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('clips', type=Path, nargs=2)
    parser.add_argument('--seconds', type=int, default=65)
    args = parser.parse_args()
    if any(p.suffix not in ('.webm', '.mp4') or not p.is_file() for p in args.clips):
        parser.error('Supply two local .webm or .mp4 files with audio')
    # Never overwrite existing user state or fixtures. Run before the first launch.
    if shell('run-as', PACKAGE, 'sh', '-c', "'if [ -e files/queue.json ] || [ -e files/fixtures ]; then echo used; fi'"):
        parser.error('Use a fresh debug install without existing playlists or fixtures')
    shell('run-as', PACKAGE, 'mkdir', '-p', 'files/fixtures')
    for index, file in enumerate(args.clips):
        with file.open('rb') as stream:
            shell('run-as', PACKAGE, 'sh', '-c', f"'cat > files/fixtures/test-{index}{file.suffix}'", stdin=stream)
    shell('am', 'start', '-W', '-n', PACKAGE + '/.PlayerActivity')
    pid = shell('pidof', PACKAGE)
    if not pid.isdecimal():
        raise SystemExit('LineUp did not start')
    url, clips = controller(pid)
    try:
        with ThreadPoolExecutor(max_workers=1) as remote:
            seen, counts, previews = exercise(url, clips, args.seconds, remote)
    finally:
        request(url, 'command', op='stop')
        audio_issue = diagnostics(pid)
    if len(seen) < 2 or not counts.get('transitions') or not previews:
        raise SystemExit('No verified transition with preview activity')
    if audio_issue or any(counts.get(key) for key in ('dropped', 'skipped', 'underruns', 'nativeUnderruns', 'stalls')):
        raise SystemExit('Playback interruption reported')


if __name__ == '__main__':
    main()

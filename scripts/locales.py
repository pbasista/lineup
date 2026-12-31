#!/usr/bin/env python3
"""Sync English source messages into translation catalogs, or check them in CI."""

import argparse
import ast
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
LOCALES = ROOT / 'web' / 'locales'
# Integer counts only. English lives at call sites; the plural is shown to translators
# by --missing. For Polish and Ukrainian integer counts never use 'other'.
FORMS = {
    'fr': ('one', 'many', 'other'), 'es': ('one', 'many', 'other'),
    'sk': ('one', 'few', 'other'), 'cs': ('one', 'few', 'other'),
    'pl': ('one', 'few', 'many'), 'uk': ('one', 'few', 'many'),
    'hu': ('one', 'other'), 'de': ('one', 'other'),
}
STRING = r'''(?:"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*')'''
CALL = re.compile(rf'\b(t|mark|tr|fmt|n|plural)\(\s*({STRING})(?:\s*,\s*({STRING}))?')
PARAM = re.compile(r'\{[a-zA-Z_]\w*\}')
# Server errors and status values stay in English over the wire. Collect complete
# messages from the modules exposing them, not from foreign media or tests.
SYSTEM = set('''controller controller/history controller/media controller/power controller/queue
    controller/tracks controller/slides controller/soundtrack controller/playback server/activity
    library library/model hardware hardware/benchmark source source/extract source/media
    source/subtitles live live/stream immich player player/events server server/download
    server/photos server/ratings shared/ratings shared/youtube controller/view cache
    library/history library/operations library/order library/portability shared/activity
    shared/http shared/presence shared/settings shared/track_preferences shared/youtube_policy'''.split())

# These short wire labels are also used as data (not all string literals in
# hardware discovery or playlist code are labels). Only display sites translate.
STATUS = {
    # Android sends these messages to both the TV and the browser. Keep the
    # wire text independent of the language selected on either display.
    'android/playback': [
        'Controller busy. Try again.', 'Player busy', 'Open LineUp on the TV to use the remote',
        'Unknown remote key', 'Playback failed', 'Playback request failed',
        'Video did not start. Press Play to try again.',
        'Unable to find audio and subtitle tracks', 'Subtitle track is unavailable',
        'Unable to resolve a playable media source', 'This media does not support seeking',
        'No playable video track was found', 'No playable audio track was found',
        'No playable media source was found', 'This stream is HDR rather than SDR. Try Auto.',
        'Cached media could not be read offline', 'The live stream exceeded the device playback buffer.',
        'This item is not completely cached for offline playback',
        'The TV is offline and this item is not completely cached in SDR.', 'The TV is offline.',
    ],
    'android/youtube': [
        'Could not start the YouTube resolver', 'Invalid YouTube resolver response.',
        'The packaged YouTube resolver stopped unexpectedly.', 'The YouTube metadata request timed out.',
        'YouTube is rate-limiting requests. Try again later.',
        'YouTube requires verification or sign-in for this request. LineUp only supports public anonymous access.',
        'This YouTube item is restricted. LineUp only supports public anonymous access.',
        'This YouTube item is not available in your region.',
        'Could not resolve YouTube metadata in time.', 'Could not resolve YouTube metadata.',
        'Could not establish a secure connection to YouTube.', 'Could not reach YouTube for metadata.',
        'This YouTube item is unavailable or has no public playable formats.',
        'The bundled YouTube JavaScript runtime is unavailable.',
        'YouTube did not offer a compatible audio stream.',
        'YouTube did not offer a compatible non-DRM video and audio stream.',
        'YouTube did not return a playable media response.',
        'Could not reach YouTube to verify the media stream.', 'YouTube metadata is unavailable.',
        'This YouTube broadcast is not available for live playback.', 'YouTube did not provide public video metadata.',
        'The bundled yt-dlp JavaScript solver could not resolve this video.',
        'YouTube did not provide a track catalog.', 'The selected YouTube audio track is not available.',
        'YouTube did not offer compatible playback formats.', 'YouTube did not offer compatible SDR video. Try Auto.',
        'YouTube did not return a public playlist.', 'The playlist contains no public videos.',
        'The YouTube preview request timed out.', 'YouTube preview metadata is unavailable.',
        'YouTube metadata is too large.',
        'YouTube rejected the renewed media stream (HTTP {status}).',
        'YouTube rejected the media stream (HTTP {status}).',
        'YouTube refused the media stream (HTTP {status}).',
        'YouTube could not provide metadata (HTTP {status}).',
        'YouTube rejected the metadata request (HTTP {status}).',
        'The media server returned HTTP {status}.',
    ],
    'hardware': ['permission denied', 'busy', 'missing', 'inaccessible', 'accessible', 'available',
                 'available (not opened)', 'server available', 'available (output not tested)',
                 'session available (mode not verified)', 'graphical session inaccessible',
                 'advertised; refresh unknown', 'selected for DRM', 'advertised', 'active',
                 'mixed', 'software', 'software decoding', 'not verified', 'no real output tested',
                 'video not verified', 'unknown', 'hardware', 'No CEC adapter',
                 'raw follower unavailable', 'busy (configured by another client)',
                 'waiting for HDMI/physical address', 'could not claim a playback address',
                 'claiming a playback address', 'available (not registered)'],
    # Decoder diagnostics use fixed messages; mpv log matching patterns are not labels.
    'hardware/benchmark/decoder': [
        'No real audio output opened', 'No real video output opened',
        'V4L2 hardware decoding was not confirmed', 'V4L2 playback attempt timed out',
        'V4L2 decoder could not start', 'V4L2 decoder is unavailable',
        'mpv ended before completing playback', 'mpv did not report playback data',
        'mpv timed out after starting playback without confirming V4L2 H.264 decoding',
        'mpv timed out after starting V4L2 hardware decoding',
        'mpv exited after starting V4L2 hardware decoding',
        'mpv rejected the V4L2 H.264 decoder', 'The V4L2 H.264 decoder device was busy',
        'Opening the V4L2 H.264 decoder device was denied',
        'FFmpeg could not open a V4L2 H.264 decoder device',
        'FFmpeg could not initialize its V4L2 H.264 decoder',
        'mpv does not support the requested V4L2 H.264 decoder',
        'mpv timed out before confirming V4L2 H.264 decoding', 'mpv timed out',
        'Video played without confirming V4L2 H.264 decoding',
        'V4L2 hardware decoding did not stay active during playback',
        'Full-size video output was not observed after startup',
        'Did not complete sustained high-frame-rate playback',
        'Queued playback did not use the DRM V4L2 path',
    ],
    'player/scenes': ['Art', 'Off (no display)', 'Artwork only', 'Artwork (waiting for a scene)',
                      'Cached scene', 'Storyboard', 'Video clip', 'Video still'],
    'server/activity': ['playback mode', 'video resolution', 'video priority', 'hardware decoding', 'volume', 'scene previews',
                        'cache limit', 'cache size', 'audio output', 'audio languages', 'subtitle languages',
                        'subtitles', 'autoplay', 'remote buttons', 'Play link now', 'Play playlist now',
                        'Queue link next', 'Queue playlist next', 'Change SponsorBlock'],
    'updater': ['Current tool installation is incomplete'],
    'live/onvif': ['Multicast unavailable. Select a saved camera or enter a local IP address.'],
}


def system_strings(text):
    for key in re.findall(r'"([A-Z][^"{}\\\n_]+)"', text):
        if ' ' not in key or not any(c.islower() for c in key):
            continue
        if key.startswith(('SELECT ', 'UPDATE ', 'INSERT ', 'PRAGMA ', 'Raspberry Pi ', 'Profile 0', 'Samsung Internet', 'IPC reader', 'HDMI probe', 'Using prefetched/', 'Prefetched URL')):
            continue
        if key == key.strip():
            yield key


def extract():
    messages = {}
    for base, pattern in [('web', '*.js'), ('src', '**/*.rs'), ('android/java', '*.java')]:
        for path in sorted((ROOT / base).glob(pattern)):
            text = path.read_text(encoding='utf-8')
            text = re.sub(r'#\[cfg\(test\)\]\s*mod \w+ \{.*?\n\}', '', text, flags=re.S)
            text = re.sub(r'^\s*//.*$', '', text, flags=re.M)
            unit = path.relative_to(ROOT / (base if base in ('web', 'src') else '')).with_suffix('').as_posix()
            for call, first, second in CALL.findall(text):
                key = ast.literal_eval(first)
                plural = call in ('n', 'plural')
                if plural and not second:
                    raise ValueError(f'{path}: use literal forms for {key}')
                other = ast.literal_eval(second) if plural else None
                if key in messages and messages[key][0] != other:
                    raise ValueError(f'{path}: ambiguous key {key}, use context|text')
                messages.setdefault(key, (other, unit))
            if base == 'src' and unit in SYSTEM:
                for key in system_strings(text):
                    messages.setdefault(key, (None, unit))
    for unit, labels in STATUS.items():
        for key in labels:
            messages.setdefault(key, (None, unit))
    return messages


def unique(items):
    obj = {}
    for key, value in items:
        if key in obj:
            raise ValueError(f'duplicate key: {key}')
        obj[key] = value
    return obj


def encode(data):
    def dump(item):
        return json.dumps(item, ensure_ascii=False)
    return '{\n' + ',\n'.join(f'  {dump(k)}: {dump(data[k])}' for k in sorted(data)) + '\n}\n'


def validate(key, other, value, forms):
    if other is not None:
        if not isinstance(value, dict) or set(value) != set(forms):
            return f'expected forms: {", ".join(forms)}'
        values = value.values()
    else:
        values = [value]
    params = set(PARAM.findall(key))
    if other and params != set(PARAM.findall(other)):
        return 'English plural placeholders differ'
    for text in values:
        if not isinstance(text, str) or not text.strip():
            return 'missing translation'
        if params != set(PARAM.findall(text)) or re.search('[{}]', PARAM.sub('', text)):
            return 'placeholder mismatch'
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sync', action='store_true', help='remove obsolete keys and add missing keys with blank translations')
    parser.add_argument('--missing', choices=FORMS, help='print work list with English plurals and source context')
    args = parser.parse_args()
    messages = extract()
    errors = 0
    for lang, forms in FORMS.items():
        if args.missing and lang != args.missing:
            continue
        path = LOCALES / f'{lang}.json'
        old = json.loads(path.read_text(encoding='utf-8'), object_pairs_hook=unique) if path.exists() else {}
        current = {}
        for key, (other, unit) in messages.items():
            value = old.get(key, dict.fromkeys(forms, '') if other else '')
            current[key] = value
            problem = validate(key, other, value, forms)
            if problem:
                if args.missing:
                    print(f'{unit}: {key}' + (f' / {other}' if other else ''))
                else:
                    print(f'{lang}: {problem}: {unit}: {key}', file=sys.stderr)
                errors += 1
        if args.sync:
            LOCALES.mkdir(exist_ok=True)
            path.write_text(encode(current), encoding='utf-8')
        elif not args.missing:
            for key in old.keys() - messages.keys():
                print(f'{lang}: obsolete: {key}', file=sys.stderr)
                errors += 1
    if not args.missing:
        print(f'{len(messages)} messages, {len(FORMS)} translations, {errors} issues')
        return int(errors != 0)


if __name__ == '__main__':
    sys.exit(main())

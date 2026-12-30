#!/usr/bin/env python3
"""Prepare a local HDR video track for LineUp's per-video HDR override."""

import argparse
from fractions import Fraction
from itertools import chain
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


COLOR_FIELDS = ('color_transfer', 'color_primaries', 'color_space', 'color_range')


def probe_video(ffprobe, source):
    fields = ','.join(COLOR_FIELDS)
    probe = subprocess.run([
        ffprobe, '-v', 'error', '-protocol_whitelist', 'file', '-threads', '2',
        '-select_streams', 'V:0', '-read_intervals', '%+1',
        '-show_entries', f'stream=width,height,{fields}:stream_side_data:frame={fields}:frame_side_data',
        '-of', 'json', '-i', source,
    ], check=True, stdout=subprocess.PIPE, text=True)
    data = json.loads(probe.stdout)
    streams = data.get('streams', ())
    if not streams:
        raise ValueError('input has no video track')
    stream = streams[0]
    frames = data.get('frames', ())
    frame = frames[0] if frames else {}
    colors = {
        key: frame[key] if frame.get(key) not in (None, 'unknown', 'unspecified') else stream.get(key)
        for key in COLOR_FIELDS
    }
    transfer = colors['color_transfer']
    if transfer not in ('smpte2084', 'arib-std-b67'):
        raise ValueError(f'expected PQ or HLG video; found transfer {transfer or "unspecified"}')
    if colors['color_primaries'] != 'bt2020' or colors['color_space'] != 'bt2020nc':
        raise ValueError('expected BT.2020 primaries and a non-constant-luminance BT.2020 matrix')
    color_range = colors['color_range']
    if color_range not in ('tv', 'pc'):
        raise ValueError('expected a signaled limited or full color range')
    return transfer, color_range, stream['width'] * stream['height'], hdr_params(chain(frames, streams))


def mastering_display(side):
    points = []
    for key in ('green', 'blue', 'red', 'white_point'):
        # WebM stores floating-point coordinates; validate at the precision of HEVC's SEI.
        x = round(Fraction(side[f'{key}_x']) * 50000)
        y = round(Fraction(side[f'{key}_y']) * 50000)
        if not (0 <= x < 50000 and 0 < y <= 50000 - x):
            return None
        points.append(f'{x},{y}')
    low = Fraction(side['min_luminance'])
    high = Fraction(side['max_luminance'])
    if not 0 <= low < high <= 10000:
        return None
    g, b, r, w = points
    return f'G({g})B({b})R({r})WP({w})L({round(high * 10000)},{round(low * 10000)})'


def content_light_level(side):
    peak = int(side['max_content'])
    average = int(side['max_average'])
    # Zero is the format's "unknown" value for either field.
    if (peak or average) and 0 <= peak <= 65535 and 0 <= average <= (peak or 65535):
        return f'{peak},{average}'
    return None


def hdr_params(records):
    mastering = light = None
    for record in records:
        for side in record.get('side_data_list', ()):
            try:
                if mastering is None and side['side_data_type'] == 'Mastering display metadata':
                    mastering = mastering_display(side)
                elif light is None and side['side_data_type'] == 'Content light level metadata':
                    light = content_light_level(side)
            except (KeyError, TypeError, ValueError, ZeroDivisionError):
                continue
        if mastering and light:
            break
    params = ['pools=4', 'frame-threads=2', 'log-level=warning']
    if mastering:
        params.append(f'master-display={mastering}')
    params.append(f'max-cll={light}' if light else 'cll=0')
    return ':'.join(params)


def prepare(video_id, source, output_dir, encoder):
    if not re.fullmatch(r'[A-Za-z0-9_-]{11}', video_id):
        raise ValueError('expected an 11-character YouTube video ID')
    source = source.resolve()
    if not source.is_file():
        raise ValueError(f'input must be a local file: {source}')
    target = output_dir.resolve() / f'{video_id}.mp4'
    if os.path.lexists(target):
        raise FileExistsError(f'output already exists: {target}')

    ffmpeg = shutil.which(encoder)
    if not ffmpeg:
        raise ValueError(f'FFmpeg executable not found: {encoder}')
    ffprobe = shutil.which(os.path.join(os.path.dirname(ffmpeg), 'ffprobe')) or shutil.which('ffprobe')
    if not ffprobe:
        raise ValueError('ffprobe not found alongside FFmpeg or on PATH')
    encoder_help = subprocess.run(
        [ffmpeg, '-hide_banner', '-h', 'encoder=libx265'],
        check=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    ).stdout
    if not re.search(r'Supported pixel formats:[^\n]*\byuv420p10le\b', encoder_help):
        raise ValueError(f'{ffmpeg} lacks 10-bit libx265 support; specify a capable binary with --ffmpeg')

    transfer, color_range, pixels, params = probe_video(ffprobe, source)
    filters = 'format=yuv420p10le,setpts=PTS-STARTPTS'
    if color_range == 'pc':
        filters = 'scale=in_range=pc:out_range=tv,' + filters
    peak_mbps = 12 if pixels <= 1920 * 1080 else 20 if pixels <= 2560 * 1440 else 30

    target.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='.prepare-hdr-', dir=target.parent) as temp:
        encoded = Path(temp) / target.name
        subprocess.run([
            ffmpeg, '-hide_banner', '-loglevel', 'warning', '-stats', '-nostdin',
            '-xerror', '-abort_on', 'empty_output', '-filter_threads', '2',
            '-protocol_whitelist', 'file', '-threads', '4', '-noautorotate', '-i', source,
            '-map', '0:V:0', '-map_metadata', '-1', '-map_chapters', '-1', '-vf', filters,
            '-fps_mode', 'passthrough', '-c:v', 'libx265', '-profile:v', 'main10',
            '-color_primaries', 'bt2020', '-colorspace', 'bt2020nc', '-color_trc', transfer, '-color_range', 'tv',
            '-preset', 'veryfast', '-crf', '20', '-g', '120',
            '-maxrate', f'{peak_mbps}M', '-bufsize', f'{2 * peak_mbps}M',
            '-x265-params', params, '-tag:v', 'hvc1', '-movflags', '+faststart', '-n', encoded,
        ], check=True)
        # Publish only a complete file, without replacing even a concurrently created target.
        try:
            os.link(encoded, target)
        except FileExistsError:
            raise FileExistsError(f'output already exists: {target}') from None
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('video_id', help='11-character YouTube video ID')
    parser.add_argument('input_file', type=Path, help='local HDR input file')
    parser.add_argument('output_directory', type=Path)
    parser.add_argument('--ffmpeg', default='ffmpeg', metavar='PATH', help='FFmpeg executable with 10-bit libx265')
    args = parser.parse_args()
    try:
        print(prepare(args.video_id, args.input_file, args.output_directory, args.ffmpeg))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'{parser.prog}: {error}\n')


if __name__ == '__main__':
    main()

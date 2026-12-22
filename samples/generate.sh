#!/usr/bin/env bash
# SPDX-License-Identifier: CC0-1.0
# The generated clips are dedicated to the public domain under CC0-1.0.
# Video is procedural (testsrc2 with moving fine texture); audio is a sine wave.
# Six seconds, SDR BT.709, 8-bit 4:2:0, closed 2-second GOPs and AAC-LC.
set -euo pipefail
cd -- "$(dirname -- "$0")"
encode() {
    local codec=$1 height=$2 width=$3 fps=$4 rate=$5
    shift 5
    ffmpeg -hide_banner -loglevel error -nostdin -y -filter_threads 2 \
        -f lavfi -i "testsrc2=size=${width}x${height}:rate=${fps},noise=alls=5:allf=t+u:all_seed=42" \
        -f lavfi -i 'sine=frequency=440:sample_rate=48000' -t 6 \
        -pix_fmt yuv420p -colorspace bt709 -color_trc bt709 -color_primaries bt709 \
        -g "$((fps * 2))" -b:v "$rate" -maxrate "$rate" -bufsize "$rate" \
        -threads 2 "$@" -c:a aac -ac 2 -b:a 64k -movflags +faststart \
        "${codec}-${height}p${fps}.mp4"
}
encode h264 360 640 30 450k -c:v libx264 -preset fast -profile:v high -sc_threshold 0
encode h264 480 854 30 700k -c:v libx264 -preset fast -profile:v high -sc_threshold 0
encode h264 720 1280 30 1400k -c:v libx264 -preset fast -profile:v high -sc_threshold 0
encode h264 1080 1920 30 2300k -c:v libx264 -preset fast -profile:v high -sc_threshold 0
encode h264 720 1280 60 2200k -c:v libx264 -preset fast -profile:v high -sc_threshold 0
encode h264 1080 1920 60 3500k -c:v libx264 -preset fast -profile:v high -sc_threshold 0
encode vp9 720 1280 30 1000k -c:v libvpx-vp9 -deadline good -cpu-used 4 -row-mt 1
encode hevc 720 1280 30 1000k -c:v libx265 -preset fast -profile:v main -tag:v hvc1 \
    -x265-params 'pools=2:frame-threads=2:log-level=error:scenecut=0:open-gop=0'

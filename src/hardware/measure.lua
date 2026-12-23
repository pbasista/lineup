-- Script loaded only in the isolated benchmark player.
local mp = require 'mp'
local utils = require 'mp.utils'
local msg = require 'mp.msg'
local kind = os.getenv('LINEUP_BENCH_KIND')
local audio_only = kind == 'audio'
local preroll = tonumber(os.getenv('LINEUP_BENCH_PREROLL'))
local first, last, timer, preroll_timer, duration
local offsets, max_gap = {}, 0

-- A timed-out process cannot emit the final measurement. Leave only bounded,
-- path-free evidence tokens; selecting/probing a decoder is not a frame.
local witness = os.getenv('LINEUP_BENCH_V4L2_WITNESS')
local observed = witness and {}
local function note(code)
    if observed[code] then return end
    local f = io.open(witness, 'a')
    if not f then return end
    f:write(code)
    f:close()
    observed[code] = true
end

if witness then
    mp.enable_messages('info')
    mp.register_event('log-message', function(e)
        if e.prefix == 'vd' or e.prefix:match('^vd/') then
            local message = e.text:match('^%s*(.-)%s*$')
            local unsupported = message:match('^Unsupported hwdec: (.+)$')
            if message == 'Using hardware decoding (v4l2m2m-copy).' then
                note('H')
            elseif unsupported == 'h264_v4l2m2m-v4l2m2m-copy' or unsupported == 'v4l2m2m-copy' then
                note('U')
            end
        elseif e.prefix == 'cplayer' then
            if e.text:match('^Error opening/initializing the selected video_out') then
                note('V')
            elseif e.text:match('^Could not open/initialize audio device') then
                note('A')
            elseif e.text:match('^AO: %[') and not e.text:match('^AO: %[null%]') then
                note('a')
            end
        elseif e.prefix:match('^ffmpeg') and e.text:match('^h264_v4l2m2m: ')
            and e.text:find('Permission denied', 1, true) then
            note('D')
        end
    end)
end

local function busy_ticks()
    local f = io.open('/proc/stat', 'r')
    if not f then return end
    local line = f:read('*l')
    f:close()
    local fields = {}
    for value in (line or ''):gmatch('%d+') do fields[#fields + 1] = tonumber(value) end
    if #fields < 8 then return end
    -- guest and guest_nice are already included in user and nice.
    local busy = fields[1] + fields[2] + fields[3] + fields[6] + fields[7] + fields[8]
    return busy, busy + fields[4] + fields[5]
end

local function sample(pos)
    local t = mp.get_time()
    if last then
        local gap = t - last.wall - (pos - last.position)
        if gap > max_gap then max_gap = gap end
    end
    local snap = {position = pos, wall = t, cpu = os.clock()}
    for _, key in ipairs({'frame-drop-count', 'decoder-frame-drop-count', 'container-fps',
                         'display-fps', 'width', 'height'}) do
        snap[key] = mp.get_property_number(key)
    end
    for _, key in ipairs({'current-ao', 'audio-device', 'current-vo', 'current-gpu-context',
                         'hwdec-current', 'hwdec-interop', 'video-codec'}) do
        snap[key] = mp.get_property(key)
    end
    if witness and not observed.H then
        local vo = snap['current-vo']
        if snap['hwdec-current'] == 'v4l2m2m-copy' then
            note('H')
        elseif vo and vo ~= '' and vo ~= 'null' and vo ~= 'no' then
            note('F')
        end
    end
    for _, track in ipairs(mp.get_property_native('track-list', {})) do
        if track.selected and track.type == 'video' then snap.codec = track.codec end
    end
    if kind == 'video-full-size' then
        local video = mp.get_property_native('video-out-params')
        local osd = mp.get_property_native('osd-dimensions')
        -- Use the on-screen video rectangle, not the ASS canvas or decoded frame.
        snap.presentation_size = {
            filtered = video and {video.w, video.h},
            drawn = osd and {
                math.max(0, osd.w - math.max(osd.ml, 0) - math.max(osd.mr, 0)),
                math.max(0, osd.h - math.max(osd.mt, 0) - math.max(osd.mb, 0)),
            },
        }
    end
    local av = mp.get_property_number('avsync')
    if av then offsets[#offsets + 1] = math.abs(av) end
    snap.busy, snap.total = busy_ticks()
    if not first then first = snap end
    last = snap
end

local function draw_overlay(pos)
    -- Exercise text and ASS composition with a moving progress bar.
    local progress = math.floor(math.min(pos / duration, 1) * 560)
    mp.set_osd_ass(1280, 720, string.format(
        '{\\an7\\pos(32,34)\\fs38\\bord2}LineUp  ·  Playback test\n' ..
        '{\\an7\\pos(33,88)\\fs22\\bord2}Muted local sample  ·  %.1f s\n' ..
        '{\\an7\\pos(33,124)\\p1\\bord0}m 0 0 l %d 0 %d 5 0 5{\\p0}',
        pos, progress, progress))
end

mp.register_event('file-loaded', function()
    -- As in normal playback, show the UI from startup, not just once timing begins.
    if not audio_only then
        duration = mp.get_property_number('duration', 6)
        draw_overlay(0)
    end
    local warmup = audio_only and 0.3 or 0.65
    timer = mp.add_periodic_timer(0.1, function()
        local pos = mp.get_property_number('time-pos')
        if not pos then return end
        if pos >= warmup then sample(pos) end
        if not audio_only then draw_overlay(pos) end
    end)
end)

if preroll then
    mp.register_event('playback-restart', function()
        if preroll_timer then return end
        preroll_timer = mp.add_timeout(preroll, function()
            mp.set_property_bool('pause', false)
        end)
    end)
end

-- Unlike the end-file event, this hook runs before mpv clears playback
-- properties. Stop polling while the last observation is still intact.
mp.add_hook('on_unload', 50, function()
    if timer then timer:kill() end
    if preroll_timer then preroll_timer:kill() end
end)

mp.register_event('end-file', function(e)
    local result = {['end'] = e.reason, error = e.error}
    if first and last then
        table.sort(offsets)
        result.first = first
        result.last = last
        result.av_samples = #offsets
        result.av_p95 = offsets[math.ceil(#offsets * 0.95)]
        result.max_stall = max_gap
    end
    local dependencies, seen = {}, {}
    local f = io.open('/proc/self/maps', 'r')
    if f then
        for line in f:lines() do
            local path = line:match('^[^ ]+ +[^ ]+ +[^ ]+ +[^ ]+ +%d+ +(/.*)')
            if path and path:find('%.so') and not seen[path] then
                seen[path] = true
                dependencies[#dependencies + 1] = path
            end
        end
        f:close()
    end
    result.dependencies = dependencies
    msg.info('LINEUP_MEASURE ' .. utils.format_json(result))
    mp.commandv('quit', e.reason == 'eof' and '0' or '1')
end)

"""Private framed RPC worker. Only extracts YouTube metadata; Media3 opens streams."""

import argparse
import base64
from collections import OrderedDict
from concurrent.futures import ThreadPoolExecutor
import contextlib
from datetime import date
import hashlib
import http.client
import json
import math
import os
import re
import shutil
import signal
import struct
import sys
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request

os.environ['YTDLP_NO_PLUGINS'] = '1'
from yt_dlp import YoutubeDL
from yt_dlp.extractor.youtube import YoutubeIE
from yt_dlp.networking.exceptions import HTTPError, SSLError, TransportError
from yt_dlp.utils import DownloadError, ExtractorError, GeoRestrictedError
from yt_dlp.utils._jsruntime import QuickJsRuntime
from yt_dlp.version import __version__ as YTDLP_VERSION

VIDEO_ID = re.compile(r'[A-Za-z0-9_-]{11}')
PLAYLIST_ID = re.compile(r'[A-Za-z0-9_-]{2,128}')
RECENT_IDS = 4
RECENT_SECONDS = 120
DIMENSIONS = ((426, 240), (640, 360), (854, 480), (1280, 720), (1920, 1080), (2560, 1440), (3840, 2160))
PHILIPS = {
    'vp9': [60] * 7, 'vp9-10': [60] * 7, 'hevc': [60] * 7, 'hevc-10': [60] * 7,
    'avc': [60, 60, 60, 60, 60, 0, 0], 'hdr10': True, 'hlg': True,
}
MAX_FRAME = 2 * 1024 * 1024
PLAYLIST_LIMIT = 5000
PLAYLIST_BATCH = 256
REQUEST_SECONDS = 35
PREVIEW_SECONDS = 2
PREVIEW_PAGE_BYTES = 2 * 1024 * 1024
PREVIEW_OEMBED_BYTES = 16 * 1024
FAST_SECONDS = 8
FULL_SECONDS = 8
FULL_UPGRADE_SECONDS = 3
STREAM_HEAD_SECONDS = 2
STREAM_HEAD_REDIRECTS = 10
INVENTORY_CHUNK = 1024 * 1024
ACCESS_ERROR = 'YouTube requires verification or sign-in for this request. LineUp only supports public anonymous access.'
RATE_ERROR = 'YouTube is rate-limiting requests. Try again later.'
RESTRICTED_ERROR = 'This YouTube item is restricted. LineUp only supports public anonymous access.'
REGION_ERROR = 'This YouTube item is not available in your region.'
LIVE_UNAVAILABLE = 'This YouTube broadcast is not available for live playback.'
VOD_STATUSES = (None, 'not_live', 'was_live')
SPONSOR_CATEGORIES = ('sponsor', 'intro', 'outro', 'selfpromo', 'interaction', 'filler', 'preview', 'music_offtopic', 'hook')


def number(value, default=0):
    return value if type(value) in (float, int) and math.isfinite(value) else default


def clean_text(raw, limit):
    if not isinstance(raw, str):
        return ''
    # Normalize line breaks and whitespace; do not retain hidden control characters.
    return ' '.join(''.join(c for c in raw if c.isspace() or unicodedata.category(c) not in ('Cc', 'Cs')).split())[:limit].rstrip()


def metadata(info):
    id = info['id']
    result = {'id': id, 'title': clean_text(info.get('title'), 384) or id,
              'duration': max(0, number(info.get('duration')))}
    channel = clean_text(info.get('channel'), 192) or clean_text(info.get('uploader'), 192)
    if channel:
        result['channel'] = channel
    thumbnail = info.get('thumbnail')
    if not artwork(thumbnail, id):
        thumbnail = next((thumb['url'] for thumb in reversed(info.get('thumbnails') or ())
                          if artwork(thumb.get('url'), id)), None)
    if thumbnail:
        result['thumbnail'] = thumbnail
    raw_date = info.get('upload_date')
    if isinstance(raw_date, str) and re.fullmatch(r'[0-9]{8}', raw_date):
        with contextlib.suppress(ValueError):
            result['upload_date'] = date.fromisoformat(f'{raw_date[:4]}-{raw_date[4:6]}-{raw_date[6:]}').isoformat()
    for field in ('view_count', 'like_count', 'dislike_count'):
        count = info.get(field)
        if type(count) is int and 0 <= count <= 2**64 - 1:
            result[field] = count
    return result


def https_on(url, domain):
    if not isinstance(url, str) or len(url) > 16384 or any(c in url for c in '\r\n\0'):
        return None
    try:
        u = urllib.parse.urlsplit(url)
        port = u.port
    except ValueError:
        return None
    host = u.hostname or ''
    if (u.scheme == 'https' and u.username is None and port in (None, 443)
            and (host == domain or host.endswith('.' + domain))
            and re.fullmatch(r'[a-z0-9.-]+', host)):
        return u


def artwork(url, id):
    u = https_on(url, 'i.ytimg.com')
    return (u is not None and len(url) <= 512 and u.hostname == 'i.ytimg.com' and u.port is None and not u.fragment
            and not any(c.isspace() or c == '\\' for c in url)
            and re.fullmatch(rf'/vi(?:_webp)?/{re.escape(id)}/[^/]+', u.path))


# Project fields at the process boundary; codecs, HDR, media IDs, naming
# and ranking are interpreted by Rust. Only WebVTT is useful to either player.
INVENTORY_FIELDS = ('id', 'title', 'channel', 'uploader', 'duration', 'thumbnail', 'thumbnails',
                    'upload_date', 'view_count', 'like_count', 'dislike_count', 'http_headers',
                    'availability', 'live_status', 'age_limit', 'has_drm')
FORMAT_FIELDS = ('format_id', 'format_note', 'url', 'protocol', 'ext', 'acodec', 'vcodec', 'width',
                 'height', 'fps', 'filesize', 'abr', 'tbr', 'language', 'language_preference',
                 'http_headers', 'dynamic_range', 'has_drm', 'rows', 'columns', 'source_preference',
                 'audio_channels', 'is_from_start')


def field_table(row, keys):
    return {key: value for key in keys
            if (value := row.get(key)) is not None
            and (type(value) is not float or math.isfinite(value))}


def safe_stream_headers(*sources):
    return {key: value for source in sources for key, value in (source.get('http_headers') or {}).items()
            if key.lower() in ('user-agent', 'referer', 'origin', 'accept', 'accept-language')
            and isinstance(value, str) and 0 < len(value) <= 2048
            and all(32 <= ord(ch) < 127 for ch in value)}


def hls_url(url):
    u = https_on(url, 'googlevideo.com')
    if u and url.isascii() and not re.search(r'[\x00-\x20\x7f\\#]', url):
        return u


def live_stream(f):
    return (f.get('protocol') == 'm3u8_native' and f.get('format_id')
            and not f.get('has_drm') and not f.get('fragments') and not f.get('is_from_start')
            and 'DAMAGED' not in (f.get('format_note') or '')
            and (u := hls_url(f.get('url'))) and u.path.startswith('/api/manifest/hls_playlist/'))


def restricted(info):
    return (info.get('availability') in ('private', 'premium_only', 'subscriber_only', 'needs_auth')
            or number(info.get('age_limit')) >= 18 or info.get('has_drm'))


def vod_inventory(info, id):
    availability = info.get('availability')
    return (info.get('id') == id and info.get('title') and not restricted(info)
            and info.get('live_status') in VOD_STATUSES and availability in (None, 'public', 'unlisted')
            and (availability is not None or number(info.get('duration')) > 0))


def project_inventory(info):
    result = field_table(info, INVENTORY_FIELDS)
    result['has_drm'] = bool(info.get('has_drm'))
    if 'thumbnails' in result:
        result['thumbnails'] = [field_table(row, ('url',)) for row in result['thumbnails']]
    status = result.get('live_status')
    if status not in VOD_STATUSES:
        # Broadcasts have no VOD timeline, captions or storyboards here.
        formats = []
        if status == 'is_live':
            if info.get('fulltitle'):
                result['title'] = info['fulltitle']  # yt-dlp adds the current time to live download filenames.
            result['duration'] = 0
            result['http_headers'] = safe_stream_headers(info)
            if result.get('availability') in ('public', 'unlisted') and not restricted(result):
                for fmt in info.get('formats') or ():
                    if live_stream(fmt):
                        row = field_table(fmt, FORMAT_FIELDS)
                        row['has_drm'] = False
                        row['http_headers'] = safe_stream_headers(fmt)
                        formats.append(row)
        result.update(formats=formats, subtitles={}, automatic_captions={})
        return result

    formats = []
    for fmt in info.get('formats') or ():
        protocol = fmt.get('protocol')
        fragments = fmt.get('fragments')
        if protocol == 'mhtml':
            if not fragments or len(fragments) > 1024:
                continue
        elif protocol != 'https' or fragments:
            continue
        row = field_table(fmt, FORMAT_FIELDS)
        row['has_drm'] = bool(fmt.get('has_drm'))
        if protocol == 'mhtml':
            row['fragments'] = [field_table(sheet, ('url', 'duration')) for sheet in fragments]
        formats.append(row)
    result['formats'] = formats
    for field in ('subtitles', 'automatic_captions'):
        result[field] = {
            tag: variants for tag, choices in (info.get(field) or {}).items()
            if (variants := [field_table(track, ('ext', 'url', 'name'))
                             for track in choices if track.get('ext') == 'vtt'])
        }
    return result


def budget_seconds(request):
    return max(0, min(REQUEST_SECONDS, number(request.get('budgetMs')) / 1000))


# Only the standalone --inspect diagnostic uses these ranking helpers; it
# can run in a plain Python installation without the Android service.
def direct_stream(f):
    return (f.get('protocol') == 'https' and f.get('ext') in ('mp4', 'm4a', 'webm')
            and f.get('format_id') and not f.get('has_drm') and not f.get('fragments')
            and not f.get('is_from_start') and 'DAMAGED' not in (f.get('format_note') or '')
            and https_on(f.get('url'), 'googlevideo.com'))


def video_class(f):
    codec = (f.get('vcodec') or '').lower()
    parts = codec.split('.')
    kind = parts[0]
    if kind in ('vp9', 'vp09'):
        if (len(parts) > 1 and parts[1] in ('1', '01', '3', '03')
                or len(parts) > 3 and parts[3] == '12'):
            return None, None
        family = 'vp9'
        high_depth = len(parts) > 1 and parts[1] in ('2', '02')
    elif kind in ('av1', 'av01'):
        if len(parts) > 3 and parts[3] == '12':
            return None, None
        family = 'av1'
        high_depth = len(parts) > 3 and parts[3] == '10'
    elif kind in ('hvc1', 'hev1', 'hevc'):
        family = 'hevc'
        high_depth = len(parts) > 1 and parts[1] == '2'
    elif kind in ('avc1', 'avc3', 'h264'):
        return (None, None) if len(parts) > 1 and parts[1][:2] in ('6e', '7a', 'f4') else ('avc', None)
    else:
        return None, None
    # yt-dlp also infers HDR10 from bit depth. Prefer an explicit transfer
    # function, then YouTube's quality label, not inferred HDR10.
    note = (f.get('format_note') or '').upper()
    transfer_at = {'vp09': 6, 'av01': 7}.get(kind, 99)
    transfer = parts[transfer_at] if len(parts) > transfer_at else ''
    if transfer not in ('', '00', '02'):
        hdr = {'18': 'hlg', '16': 'hdr10'}.get(transfer)
    elif re.search(r'\bHLG\b', note) or f.get('dynamic_range') == 'HLG':
        hdr = 'hlg'
    else:
        hdr = 'hdr10' if re.search(r'\bHDR(?:10)?\b', note) else None
    return family + ('-10' if high_depth or hdr else ''), hdr


def nominal_fps(fps):
    nominal = round(fps)
    # The fractional NTSC rate may itself be reported rounded to 2 decimals.
    return nominal if abs(fps - nominal * 1000 / 1001) <= 0.005 else fps


def video_score(f, caps, limit, prefer_fps):
    family, hdr = video_class(f)
    rates = caps.get(family)
    if not rates or (hdr and caps.get(hdr) is not True):
        return None
    height = number(f.get('height'))
    width = number(f.get('width'))
    if height <= 0 or width <= 0 or (limit > 0 and (height > limit or width > 2 * limit)):
        return None
    fps = number(f.get('fps')) or 30
    for (long_edge, short_edge), rate in zip(DIMENSIONS, rates):
        if max(width, height) <= long_edge and min(width, height) <= short_edge and number(rate) + 0.001 >= fps:
            preference = {'vp9': 4, 'hevc': 3, 'av1': 2, 'avc': 1}
            return (nominal_fps(fps) if prefer_fps else 0, bool(hdr), height * width,
                    0 if prefer_fps else fps, preference[family.split('-')[0]],
                    number(f.get('source_preference')), number(f.get('tbr')))
    return None


def quality_target(caps, limit, min_rate):
    # Match the native resolver: prefer offered HEVC, but don't wait for
    # hypothetical HEVC or UHD AVC renditions solely because a decoder exists.
    max_tier = max((i for i, (_, short) in enumerate(DIMENSIONS) if limit <= 0 or limit >= short),
                   default=0)
    hdr = caps.get('hdr10') is True or caps.get('hlg') is True
    targets = ((hdr and family.endswith('-10'), min(i, max_tier, 4 if family == 'avc' else max_tier), rate)
               for family in ('vp9', 'vp9-10', 'av1', 'av1-10', 'avc')
               for i, raw in zip(range(len(DIMENSIONS)), caps.get(family) or ())
               if (rate := number(raw)) > 0 and nominal_fps(rate) + 0.001 >= min_rate)
    want_hdr, tier, fps = max(targets, default=(False, 0, 0))
    return want_hdr, DIMENSIONS[tier - 1] if tier else (0, 0), fps


def describe(f):
    _, hdr = video_class(f)
    return {'format': f['format_id'], 'width': number(f.get('width')), 'height': number(f.get('height')),
            'fps': number(f.get('fps')), 'codec': f.get('vcodec'), 'hdr': hdr or False,
            'bytes': number(f.get('filesize'))}


class NoRedirect(urllib.request.HTTPRedirectHandler):
    # Let the default error handler surface these statuses without parsing Location.
    def http_error_302(self, *args):
        return None

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def stream_head(opener, url, headers, result):
    # urllib's automatic redirects can turn HEAD into GET. Keep every hop HEAD
    # and under the caller's single deadline.
    def route(parts):
        # Fragments, hostname case, and explicit default ports don't change the route.
        return parts.hostname, parts.path or '/', parts.query

    seen = {route(urllib.parse.urlsplit(url))}
    redirects = 0
    while True:
        request = urllib.request.Request(url, method='HEAD', headers=headers)
        if redirects:
            result['redirects'] = redirects
        try:
            response = opener.open(request, timeout=STREAM_HEAD_SECONDS)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            status, fields = response.status, response.headers
        if status in (200, 206):
            html = fields.get_content_type() in ('text/html', 'application/xhtml+xml')
            return status, 'http-rejected' if html else None
        if status == 429:
            return status, 'rate'
        if status == 451:
            return status, 'restricted'
        if status in (401, 407) or 'WWW-Authenticate' in fields or 'Proxy-Authenticate' in fields:
            return status, 'http-rejected'
        if 'Retry-After' in fields:
            return status, 'rate'
        if status in (403, 404, 410):
            return status, 'stream-rejected'
        if status not in (301, 302, 303, 307, 308):
            return status, 'network' if status >= 500 else 'unavailable'

        location = fields.get('Location')
        if not location or not location.isascii() or re.search(r'[\x00-\x20\x7f\\]', location):
            return status, 'unavailable'
        try:
            reference = urllib.parse.urlsplit(location)
            if (reference.scheme or location.startswith('//')) and not reference.netloc:
                return status, 'unavailable'
            target = urllib.parse.urljoin(url, location)
        except ValueError:
            return status, 'unavailable'
        if not (parts := https_on(target, 'googlevideo.com')):
            return status, 'unavailable'

        key = route(parts)
        if redirects == STREAM_HEAD_REDIRECTS or key in seen:
            return status, 'stream-rejected'
        seen.add(key)
        url = target
        redirects += 1


def sponsor_rows(video):
    prefix = hashlib.sha256(video.encode('ascii')).hexdigest()[:5]
    query = urllib.parse.urlencode({'categories': json.dumps(SPONSOR_CATEGORIES, separators=(',', ':')),
                                    'actionType': 'skip', 'service': 'YouTube'})
    url = f'https://sponsor.ajay.app/api/skipSegments/{prefix}?{query}'
    try:
        opener = urllib.request.build_opener(NoRedirect(), urllib.request.ProxyHandler({}))
        request = urllib.request.Request(url, headers={'User-Agent': 'LineUp Android'})
        with opener.open(request, timeout=2) as response:
            body = response.read(512 * 1024 + 1)
        if len(body) <= 512 * 1024:
            rows = json.loads(body)
            if isinstance(rows, list):
                for row in rows:
                    if isinstance(row, dict) and row.get('videoID') == video and isinstance(row.get('segments'), list):
                        return sponsor_markers(row['segments'][:1024])
                return []
    except urllib.error.HTTPError as error:
        error.close()
        if error.code == 404:
            return []
    except (OSError, http.client.HTTPException, ValueError, OverflowError, RecursionError):
        pass
    return None


def sponsor_markers(rows):
    result = []
    for row in rows:
        if not isinstance(row, dict) or row.get('actionType') != 'skip' or row.get('category') not in SPONSOR_CATEGORIES:
            continue
        segment = row.get('segment')
        if not isinstance(segment, list) or len(segment) != 2:
            continue
        start, end = (number(v, -1) for v in segment)
        measured = number(row.get('videoDuration'))
        if 0 <= start < end:
            result.append({'start': start, 'end': end, 'category': row['category'], 'videoDuration': measured})
    return sorted(result, key=lambda row: (row['start'], -row['end'], row['category']))


class SponsorLookups:
    def __init__(self):
        self.pool = ThreadPoolExecutor(max_workers=2, thread_name_prefix='lineup-sponsor')
        self.pending = {}
        self.recent = {}

    @staticmethod
    def fetch(id):
        rows = sponsor_rows(id)
        return time.monotonic() + (900 if rows is not None else 15), rows

    def start(self, id):
        for key, job in tuple(self.pending.items()):
            if job.done():
                self.recent[key] = job.result()
                del self.pending[key]
        now = time.monotonic()
        for key, (expires, _) in tuple(self.recent.items()):
            if expires <= now:
                del self.recent[key]
        while len(self.recent) > 32:
            del self.recent[next(iter(self.recent))]
        if id not in self.recent and id not in self.pending and len(self.pending) < 2:
            self.pending[id] = self.pool.submit(self.fetch, id)

    def result(self, id, duration):
        self.start(id)
        if id not in self.recent:
            return {'segmentsPending': True}
        rows = self.recent[id][1]
        if rows is None:
            return {}
        return {'segments': [row for row in rows
                             if row['start'] < duration and row['end'] <= duration + 1
                             and (not row['videoDuration'] or abs(row['videoDuration'] - duration) <= 1)]}


EXTRACT_PREFIX = re.compile(r'^(?:error: |warning: )?(?:\[youtube(?::tab)?\] )?(?:[a-z0-9_-]{11}: )?')
EXTRACT_HTTP = re.compile(r'^(?:unable to download [^:\n]+: )?http error ([45]\d\d)\b', re.ASCII)
EXTRACT_DENIAL_STATUS = (401, 403, 429, 451)


def diagnostic(message):
    return EXTRACT_PREFIX.sub('', message.lower().replace('’', "'"), count=1)


def diagnostic_status(text):
    if match := EXTRACT_HTTP.match(text):
        return int(match[1])
    return None


def playability_failure(text):
    # Match the final playability reason, not generic phrases in hints,
    # optional-client warnings, or diagnostic URLs.
    if '. youtube is requiring a captcha challenge before playback' in text:
        return failure('access', ACCESS_ERROR, reason='verification')
    text = text.removeprefix('video unavailable. ').removeprefix('please ')
    if text.startswith("this content isn't available, try again later"):
        return failure('access', RATE_ERROR, reason='rate')
    if text.startswith(('the uploader has not made this video available in your country',
                        'this video is not available in your country',
                        'this video is not available in your region')):
        return failure('access', REGION_ERROR, reason='restricted')
    if text.startswith(('private video', 'this video is private', 'video is private',
                        'this video is drm protected', 'this video is age-restricted',
                        'sign in to confirm your age', 'sign in to verify your age',
                        'join this channel to get access to members-only content',
                        'this video is members-only', 'this video is premium-only',
                        'this video is only available for registered users')):
        return failure('access', RESTRICTED_ERROR, reason='restricted')
    if (text.startswith(('sign in ', 'sign in.', 'log in ', 'log in.', 'login required'))
            or text in ('sign in', 'log in')):
        return failure('access', ACCESS_ERROR, reason='verification')
    return None


class QuietLogger:
    def __init__(self):
        self.reset()

    def reset(self):
        self.ejs_failed = False
        self.solver_runs = 0
        self.warning_reason = None
        self.warning_status = None
        self.live_status = None

    def debug(self, message):
        if 'Running QuickJS: ' in message:
            self.solver_runs += 1

    def warning(self, message):
        # Only retain classifications; upstream diagnostics can contain signed URLs.
        text = diagnostic(message)
        if text.startswith(('this video is age-restricted;', 'this video is age-restricted and ')):
            self.warning_reason = 'age-gated'
        elif text.startswith('this video is drm protected and only images are available'):
            self.warning_reason = 'drm-only'
        elif self.warning_reason is None:
            if text.startswith('one or more player clients are being asked to sign in;'):
                self.warning_reason = 'client-sign-in'
            elif text.startswith('some ') and 'formats have been skipped as they are drm protected.' in text:
                self.warning_reason = 'format-drm'
        status = diagnostic_status(text)
        if status in EXTRACT_DENIAL_STATUS and self.warning_status not in (429, 451):
            self.warning_status = status
        if 'challenge solving failed' in text or 'signature solving failed' in text:
            self.ejs_failed = True

    def restricted_item(self):
        return self.warning_reason in ('age-gated', 'drm-only')

    def error(self, _message):
        pass


class MetadataDeadline(BaseException):
    """Deadline that must propagate through yt-dlp and its runtime providers."""


def elapsed_ms(start):
    return int((time.monotonic() - start) * 1000)


def phase(timing, name, deadline, action, *args):
    start = time.monotonic()
    try:
        seconds = deadline - start
        if seconds <= 0:
            raise MetadataDeadline()
        signal.setitimer(signal.ITIMER_REAL, seconds)
        return action(*args)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        timing[name] = elapsed_ms(start)


def failure(kind, message, *, reason=None):
    return reason or kind, {'error': message, 'errorKind': kind}


def extraction_http_error(status):
    if status == 429:
        return failure('access', RATE_ERROR, reason='rate')
    if status == 451:
        return failure('access', RESTRICTED_ERROR, reason='restricted')
    if status == 408 or 500 <= status < 600:
        return failure('network', f'YouTube could not provide metadata (HTTP {status}).', reason='temporary')
    return failure('rejected', f'YouTube rejected the metadata request (HTTP {status}).', reason='http-rejected')


def extraction_error(error, logger, timing, phase_name):
    if isinstance(error, DownloadError):
        original = error.__context__ or (error.exc_info and error.exc_info[1])
    else:
        original = error
    cause = original.cause if isinstance(original, ExtractorError) else original
    if isinstance(original, ExtractorError):
        text = diagnostic(original.orig_msg)
    else:
        text = diagnostic(str(error)) if isinstance(error, DownloadError) else ''
    if isinstance(cause, HTTPError):
        status = cause.status
    elif isinstance(cause, urllib.error.HTTPError):
        status = cause.code
    else:
        status = diagnostic_status(text)
    # A failed extraction after an authorization/rate response isn't a cue
    # to try other profiles, even if the extractor discarded that response.
    if logger.warning_status is not None and status not in EXTRACT_DENIAL_STATUS:
        status = logger.warning_status
    if status is not None:
        timing[f'{phase_name}ExtractStatus'] = status
    if isinstance(original, GeoRestrictedError):
        return failure('access', REGION_ERROR, reason='restricted')
    if logger.restricted_item():
        return failure('access', RESTRICTED_ERROR, reason='restricted')
    if restriction := playability_failure(text):
        return restriction
    if status is not None:
        return extraction_http_error(status)
    if isinstance(error, MetadataDeadline):
        return failure('timeout', 'Could not resolve YouTube metadata in time.')
    if isinstance(cause, SSLError):
        return failure('network', 'Could not establish a secure connection to YouTube.', reason='metadata')
    if isinstance(cause, (TransportError, TimeoutError, ConnectionError, urllib.error.URLError)):
        return failure('network', 'Could not reach YouTube for metadata.', reason='temporary')
    if isinstance(error, (DownloadError, ExtractorError)):
        if logger.live_status in ('is_upcoming', 'post_live'):
            return failure('unavailable', LIVE_UNAVAILABLE, reason='unsupported')
        if text.startswith(('requested format is not available', 'no video formats found')):
            if logger.ejs_failed:
                return failure('solver', 'The bundled yt-dlp JavaScript solver could not resolve this video.')
            return failure('no-streams', LIVE_UNAVAILABLE if logger.live_status == 'is_live'
                           else 'YouTube did not offer compatible playback formats.')
        return failure('unavailable', 'This YouTube item is unavailable or has no public playable formats.')
    return failure('metadata', 'Could not resolve YouTube metadata.')


def preview_body(opener, url, limit):
    try:
        request = urllib.request.Request(url, headers={'User-Agent': 'LineUp Android'})
        with opener.open(request, timeout=PREVIEW_SECONDS) as response:
            if response.status == 200 and int(response.headers.get('Content-Length', 0)) <= limit:
                data = response.read(limit + 1)
                if len(data) <= limit:
                    return data
    except (OSError, http.client.HTTPException, ValueError):
        pass
    return b''


def oembed(opener, url):
    body = preview_body(opener, 'https://www.youtube.com/oembed?' +
                        urllib.parse.urlencode({'url': url, 'format': 'json'}), PREVIEW_OEMBED_BYTES)
    try:
        data = json.loads(body)
        if isinstance(data, dict):
            return data
    except ValueError:
        pass
    return {}


def at(value, *path):
    for key in path:
        if not isinstance(value, dict):
            return None
        value = value.get(key)
    return value


def array(value):
    return value if isinstance(value, list) else ()


def label(value, limit=120):
    if isinstance(value, dict):
        value = (value.get('simpleText') or value.get('content') or
                 ''.join(part for run in array(value.get('runs')) if isinstance(part := at(run, 'text'), str)))
    return clean_text(value, limit)


def playlist_preview_page(opener, url):
    body = preview_body(opener, url + '&hl=en&ucbcb=1', PREVIEW_PAGE_BYTES)
    marker = b'>var ytInitialData = '
    offset = body.find(marker)
    if offset < 0:
        return {}
    try:
        data, _ = json.JSONDecoder().raw_decode(body[offset + len(marker):].decode().lstrip())
    except ValueError:
        return {}
    header = at(data, 'header', 'playlistHeaderRenderer')
    modern = at(data, 'header', 'pageHeaderRenderer', 'content', 'pageHeaderViewModel')
    sidebar = array(at(data, 'sidebar', 'playlistSidebarRenderer', 'items'))
    primary = next((p for row in sidebar if (p := at(row, 'playlistSidebarPrimaryInfoRenderer'))), {})
    title = (label(at(data, 'metadata', 'playlistMetadataRenderer', 'title')) or label(at(header, 'title')) or
             label(at(modern, 'title', 'dynamicTextViewModel', 'text')) or label(at(primary, 'title')))
    author = label(at(header, 'ownerText'))
    if not author:
        for row in sidebar:
            author = label(at(row, 'playlistSidebarSecondaryInfoRenderer', 'videoOwner', 'videoOwnerRenderer', 'title'))
            if author:
                break
    if not author:
        rows = array(at(modern, 'metadata', 'contentMetadataViewModel', 'metadataRows'))
        for row in rows:
            for part in array(at(row, 'metadataParts')):
                text = at(part, 'text')
                for run in array(at(text, 'commandRuns')):
                    owner = at(run, 'onTap', 'innertubeCommand', 'browseEndpoint', 'browseId')
                    if isinstance(owner, str) and owner.startswith('UC'):
                        author = label(text)
                        break
                if author:
                    break
            if author:
                break
    result = {}
    if title:
        result['title'] = title
    if author:
        result['author'] = author
    # Hidden entries make the advertised count unreliable. Only use playlist
    # headers, not any video renderer or lazy-loaded entries.
    stats = array(at(primary, 'stats'))
    if stats and not at(data, 'alerts'):
        match = re.fullmatch(r'([0-9]{1,10}|[0-9]{1,3}(?:,[0-9]{3}){1,3}) (video|videos)', label(stats[0]))
        if match:
            count = int(match[1].replace(',', ''))
            if count <= 2**32 - 1 and (count == 1) == (match[2] == 'video'):
                result['count'] = count
    return result


class BroadcastYoutubeIE(YoutubeIE):
    @classmethod
    def ie_key(cls):
        return YoutubeIE.ie_key()

    def _extract_formats_and_subtitles(self, video_id, player_responses, player_url_map, live_status, duration):
        # yt-dlp already knows the live status here, before fetching manifests.
        # Keep the original VOD extraction and all upstream playability errors.
        self.get_param('logger').live_status = live_status
        formats = super()._extract_formats_and_subtitles(video_id, player_responses, player_url_map,
                                                         live_status, duration)
        if live_status != 'is_live':
            yield from formats
            return
        youtube = self.get_param('extractor_args')['youtube']
        skip = youtube['skip']
        youtube['skip'] = ['dash']
        try:
            yield from formats
        finally:
            youtube['skip'] = skip

    def _extract_m3u8_formats_and_subtitles(self, m3u8_url, *args, **kwargs):
        if kwargs.get('live') is not True or not hls_url(m3u8_url):
            return [], {}
        return super()._extract_m3u8_formats_and_subtitles(m3u8_url, *args, **kwargs)


class Worker:
    def __init__(self, qjs):
        self.qjs = qjs
        self.logger = QuietLogger()
        self.options = {
            'skip_download': True, 'simulate': True, 'check_formats': False,
            'quiet': True, 'noprogress': True, 'logger': self.logger,
            'cachedir': False, 'socket_timeout': 5, 'retries': 0, 'extractor_retries': 0,
            'js_runtimes': {}, 'remote_components': set(), 'proxy': '', 'geo_bypass': False,
        }
        self.fast = self.video_extractor()
        self.recovery = None
        self.full = None
        self.fresh = None
        self.parts = b''
        self.playlists = None
        self.recent = OrderedDict()
        self.media = urllib.request.build_opener(NoRedirect(), urllib.request.ProxyHandler({}))
        self.sponsor = SponsorLookups()

    def video_extractor(self, *, player_client=None, **options):
        # Register the one allowed extractor without loading the global catalog
        # or running the verbose startup probes. Extraction still uses yt-dlp's
        # normal result processing and anonymous defaults.
        youtube = {'skip': ['hls', 'dash']}
        if player_client:
            youtube['player_client'] = [player_client]
        downloader = YoutubeDL({**self.options, **options, 'noplaylist': True, 'format': 'b/bv/ba',
                                 'extractor_args': {'youtube': youtube},
                                 'allowed_extractors': ['youtube']}, auto_init=False)
        downloader.add_info_extractor(BroadcastYoutubeIE())
        return downloader

    def preview(self, id, playlist):
        if playlist:
            url = f'https://www.youtube.com/playlist?list={id}'
            result = {} if id.startswith('RD') else playlist_preview_page(self.media, url)
            if 'title' not in result or 'author' not in result:
                try:
                    data = oembed(self.media, url)
                except MetadataDeadline:
                    if not result:
                        raise
                    return result
                for key, source in (('title', 'title'), ('author', 'author_name')):
                    if key not in result and (text := clean_text(data.get(source), 120)):
                        result[key] = text
        else:
            data = oembed(self.media, f'https://www.youtube.com/watch?v={id}')
            title = clean_text(data.get('title'), 384)
            channel = clean_text(data.get('author_name'), 192)
            result = {'id': id, 'title': title, 'channel': channel} if title and channel else {}
            if result and artwork(data.get('thumbnail_url'), id):
                result['thumbnail'] = data['thumbnail_url']
        return result or failure('unavailable', 'YouTube preview metadata is unavailable.')[1]

    def playlist(self, id):
        if self.playlists is None:
            self.playlists = YoutubeDL({**self.options, 'extract_flat': 'in_playlist', 'playlistend': PLAYLIST_LIMIT + 1,
                                        'allowed_extractors': ['youtube:tab']})
        info = self.playlists.extract_info(f'https://www.youtube.com/playlist?list={id}', download=False)
        if not info or info.get('_type') != 'playlist':
            return {'error': 'YouTube did not return a public playlist.'}
        entries = info.get('entries', [])
        if len(entries) > PLAYLIST_LIMIT:
            return {'error': f'This playlist exceeds the {PLAYLIST_LIMIT}-item limit.'}
        items = [field_table(e, ('id', 'title', 'channel', 'uploader', 'duration', 'thumbnail',
                                 'thumbnails', 'upload_date', 'view_count', 'like_count', 'dislike_count'))
                 for e in entries if e and VIDEO_ID.fullmatch(e.get('id') or '')
                 and e.get('availability') != 'private' and e.get('title') not in ('[Deleted video]', '[Private video]')]
        if not items:
            return {'error': 'The playlist contains no public videos.'}
        return {**field_table(info, ('title', 'channel', 'uploader')), 'id': id, 'items': items}

    def recent_infos(self, id):
        infos = self.recent.get(id)
        if not infos:
            return {}
        now = time.monotonic()
        for profile in tuple(infos):
            if infos[profile][0] <= now:
                del infos[profile]
        if infos:
            self.recent.move_to_end(id)
        else:
            del self.recent[id]
        return infos

    def remember(self, id, profile, info):
        infos = self.recent.setdefault(id, {})
        infos[profile] = (time.monotonic() + RECENT_SECONDS, info)
        self.recent.move_to_end(id)
        if len(self.recent) > RECENT_IDS:
            self.recent.popitem(last=False)

    def inventory(self, timing, profile, id, cache_only=False):
        start = time.monotonic()
        cached = self.recent_infos(id).get(profile)
        if cached is not None:
            timing[f'{profile}ExtractMs'] = 0
            return cached[1], None
        if cache_only:
            return None, ('uncached', {})
        try:
            if profile == 'full':
                if self.full is None:
                    runtime = QuickJsRuntime(self.qjs).info if self.qjs else None
                    if not runtime or not runtime.supported:
                        self.qjs = None
                        return None, failure('runtime-unavailable', 'The bundled YouTube JavaScript runtime is unavailable.')
                    self.full = self.video_extractor(js_runtimes={'quickjs': {'path': runtime.path}}, verbose=True)
                extractor = self.full
            elif profile == 'recovery':
                if self.recovery is None:
                    self.recovery = self.video_extractor(player_client='ios_producer')
                extractor = self.recovery
            else:
                extractor = self.video_extractor() if profile == 'fresh' else self.fast
            info = extractor.extract_info(f'https://www.youtube.com/watch?v={id}', download=False)
        finally:
            timing[f'{profile}ExtractMs'] = elapsed_ms(start)
            if profile == 'full':
                timing['fullSolverRuns'] = self.logger.solver_runs
        if self.logger.restricted_item():
            return None, failure('access', RESTRICTED_ERROR, reason='restricted')
        if self.logger.warning_status in (429, 451):
            return None, extraction_http_error(self.logger.warning_status)

        inventory = project_inventory(info or {})
        timing[f'{profile}Availability'] = inventory.get('availability') or 'unknown'
        # Rust classifies the projected metadata; only valid VOD inventories may be retained.
        if vod_inventory(inventory, id):
            if profile == 'fresh':
                self.fresh = id, extractor, inventory
            else:
                self.remember(id, profile, inventory)
        return inventory, None

    def inventory_rpc(self, request, id, start):
        profile = request['profile']
        timing = {}
        if request.get('refresh') is True:
            self.recent.pop(id, None)
        if profile in ('fast', 'fresh'):
            self.fresh = None
        self.logger.reset()
        try:
            if request.get('cacheOnly') is True:
                info, error = self.inventory(timing, profile, id, True)
            else:
                deadline = start + budget_seconds(request)
                info, error = phase(timing, profile, deadline, self.inventory, timing, profile, id)
        except (DownloadError, ExtractorError, MetadataDeadline, TransportError, HTTPError, OSError, ValueError) as exc:
            info, error = None, extraction_error(exc, self.logger, timing, profile)
        if (info.get('live_status') if info is not None else self.logger.live_status) not in VOD_STATUSES:
            self.recent.pop(id, None)
            if self.fresh and self.fresh[0] == id:
                self.fresh = None
        if (request.get('sponsor') is True and info is not None and vod_inventory(info, id)
                and any(f.get('protocol') == 'https' for f in info['formats'])):
            self.sponsor.start(id)
        if self.logger.warning_status is not None:
            timing.setdefault(f'{profile}ExtractStatus', self.logger.warning_status)
        warning = self.logger.warning_reason
        if warning is None and self.logger.warning_status is not None:
            warning = 'rate' if self.logger.warning_status == 429 else 'http-rejected'
        if warning is not None:
            timing[f'{profile}ExtractWarning'] = warning
        result = {'recentProfiles': list(self.recent_infos(id)), 'runtimeAvailable': bool(self.qjs or self.full),
                  'solverFailed': self.logger.ejs_failed, 'worker': YTDLP_VERSION, '_timing': timing}
        if error is not None:
            reason, detail = error
            return {**result, **detail, 'reason': reason}
        return {**result, 'info': info}

    def verify(self, request, start):
        url = request.get('url')
        if not https_on(url, 'googlevideo.com'):
            return {'reason': 'unavailable'}
        result = {}
        try:
            status, reason = phase({}, 'head', start + budget_seconds(request), stream_head,
                                   self.media, url, request['headers'], result)
            result.update(status=status, reason=reason)
        except MetadataDeadline:
            result['reason'] = 'timeout'
        except (OSError, http.client.HTTPException, ValueError):
            result['reason'] = 'network'
        return result

    def handle(self, request):
        id, op = request.get('id', ''), request.get('op')
        if not isinstance(id, str):
            return {'error': 'Invalid YouTube ID.'}
        start = time.monotonic()
        timing = {}
        if op == 'playlist' and PLAYLIST_ID.fullmatch(id):
            self.logger.reset()
            try:
                result = phase(timing, 'playlist', start + REQUEST_SECONDS, self.playlist, id)
            except (DownloadError, ExtractorError, MetadataDeadline, TransportError, HTTPError, OSError, ValueError) as error:
                _, result = extraction_error(error, self.logger, timing, 'playlist')
        elif op == 'preview' and (PLAYLIST_ID if request.get('playlist') is True else VIDEO_ID).fullmatch(id):
            try:
                result = phase(timing, 'preview', start + PREVIEW_SECONDS, self.preview, id, request.get('playlist') is True)
            except MetadataDeadline:
                result = failure('timeout', 'The YouTube preview request timed out.')[1]
        elif op == 'sponsor' and VIDEO_ID.fullmatch(id) and (duration := number(request.get('duration'))) > 0:
            return self.sponsor.result(id, duration)
        elif op == 'inventory' and VIDEO_ID.fullmatch(id) and request.get('profile') in ('fast', 'fresh', 'recovery', 'full'):
            return self.inventory_rpc(request, id, start)
        elif op == 'inventoryPart' and type(part := request.get('part')) is int and 0 < part < 16:
            offset = part * INVENTORY_CHUNK
            chunk = self.parts[offset:offset + INVENTORY_CHUNK]
            if offset + INVENTORY_CHUNK >= len(self.parts):
                self.parts = b''
            return {'chunk': base64.b64encode(chunk).decode('ascii')}
        elif op == 'verify':
            return self.verify(request, start)
        elif op == 'renew' and self.fresh and self.fresh[0] == id:
            self.fast = self.fresh[1]
            self.remember(id, 'fast', self.fresh[2])
            self.fresh = None
            return {}
        else:
            return {'error': 'Invalid resolver request.'}
        timing['total'] = elapsed_ms(start)
        result['_timing'] = timing
        return result


def inspect_video(worker, request):
    id = request.get('id', '')
    if not isinstance(id, str) or not VIDEO_ID.fullmatch(id):
        return {'error': 'Invalid YouTube ID.'}
    caps = request.get('caps')
    if caps is None:
        caps = PHILIPS
    limit = number(request.get('maxHeight'))
    if limit <= 0:
        limit = number(caps.get('maxHeight'))
    prefer_fps = request.get('prefer_fps') is True
    start = time.monotonic()
    timing = {}
    best = None
    offered_quality = ()
    offered_fps = 0
    rejected = set()

    def inspect_live(f):
        return live_stream(f) and (f.get('acodec') or '').split('.')[0].lower() in ('aac', 'mp4a')

    def attempt(profile, seconds):
        nonlocal best, offered_quality, offered_fps
        end = min(start + REQUEST_SECONDS, time.monotonic() + seconds)
        before = time.monotonic()
        response = worker.inventory_rpc({'profile': profile, 'budgetMs': max(0, (end - before) * 1000)}, id, before)
        timing.update(response['_timing'])
        reason = response.get('reason')
        info = response.get('info')
        if info is not None:
            status = info.get('live_status')
            if info.get('id') != id or not info.get('title'):
                reason = 'unsupported'
                response['error'] = 'YouTube did not provide public video metadata.'
            elif restricted(info):
                reason, detail = failure('access', RESTRICTED_ERROR, reason='restricted')
                response.update(detail)
            elif status == 'is_live' and info.get('availability') in ('public', 'unlisted'):
                options = ((score, fmt) for fmt in info['formats'] if inspect_live(fmt)
                           and (score := video_score(fmt, caps, limit, prefer_fps)) is not None)
                selected = max(options, key=lambda row: row[0], default=None)
                if selected:
                    score, fmt = selected
                    best = score, fmt, info, profile
                    reason = None
                else:
                    best = None
                    reason = 'no-streams'
                    response['error'] = LIVE_UNAVAILABLE
            elif status not in VOD_STATUSES:
                reason = 'unsupported'
                response['error'] = LIVE_UNAVAILABLE
            elif not vod_inventory(info, id):
                reason = 'unavailable'
                response['error'] = 'YouTube did not provide public video metadata.'
            else:
                reason = 'reduced-formats' if best else 'no-streams'
                formats = [(score, f) for f in info['formats']
                           if f.get('acodec') == 'none' and direct_stream(f)
                           and (score := video_score(f, caps, limit, prefer_fps)) is not None]
                for score, _ in formats:
                    offered_quality = max(offered_quality, score[:3])
                    offered_fps = max(offered_fps, score[3])
                head = f'{profile}VideoHead'
                for score, fmt in sorted(formats, key=lambda row: row[0], reverse=True):
                    if best and score <= best[0]:
                        break
                    if fmt['url'] in rejected:
                        reason = 'stream-rejected'
                        continue
                    if timing.get(head + 'Count', 0) >= 2:
                        break
                    headers = safe_stream_headers(info, fmt)
                    head_start = time.monotonic()
                    timing[head + 'Count'] = timing.get(head + 'Count', 0) + 1
                    verification = worker.verify({'url': fmt['url'], 'headers': headers,
                                                  'budgetMs': max(0, (end - head_start) * 1000)}, head_start)
                    elapsed = f'{profile}HeadMs'
                    timing[elapsed] = timing.get(elapsed, 0) + elapsed_ms(head_start)
                    if status := verification.get('status'):
                        timing.setdefault(head, status)
                        timing[head + 'Last'] = status
                    reason = verification.get('reason')
                    if reason == 'rate':
                        response.update(failure('access', RATE_ERROR)[1])
                        break
                    if reason == 'restricted':
                        response.update(failure('access', RESTRICTED_ERROR)[1])
                        break
                    if reason == 'http-rejected':
                        if not best:
                            response.update(failure('rejected', 'YouTube refused the media stream.')[1])
                        break
                    if reason == 'stream-rejected':
                        rejected.add(fmt['url'])
                        continue
                    if reason is None:
                        best = score, fmt, info, profile
                        if profile == 'fresh':
                            worker.handle({'op': 'renew', 'id': id})
                    break
        timing[profile] = elapsed_ms(before)
        timing[f'{profile}Outcome'] = 'unavailable' if reason == 'unsupported' else reason or 'ok'
        return reason, response

    reason, result = attempt('fast', FAST_SECONDS)
    renewal = reason == 'stream-rejected'
    if renewal:
        timing['fallback'] = reason
        reason, result = attempt('fresh', FAST_SECONDS)

    def full_quality():
        if not best:
            return False
        score, fmt, info, _ = best
        if info.get('live_status') == 'is_live':
            return True
        width, height = fmt['width'], fmt['height']
        if score[:3] < offered_quality:
            return False
        hdr, (long, short), fps = quality_target(caps, limit, score[0])
        if not prefer_fps and nominal_fps(score[3]) + 0.001 < nominal_fps(min(fps, offered_fps)):
            return False
        # A cropped upload still qualifies if either edge exceeds the
        # preceding resolution tier.
        return (not hdr or score[1]) and (max(width, height) > long or min(width, height) > short)

    downgrade = 'inventory-limited'
    terminal = ('verification', 'rate', 'restricted', 'http-rejected', 'unsupported')
    if reason in (None, 'stream-rejected', 'no-streams', 'reduced-formats', 'solver', 'timeout', 'temporary') and not full_quality():
        timing.setdefault('fallback', reason or 'reduced-formats')
        profiles = ('full',) if reason == 'temporary' else ('recovery', 'full') if renewal else ('full', 'recovery')
        for profile in profiles:
            if full_quality():
                break
            if profile == 'recovery' and best:
                continue
            if profile == 'full' and not (worker.qjs or worker.full):
                timing['fullOutcome'] = downgrade = 'runtime-unavailable'
                continue
            reason, result = attempt(profile, FULL_UPGRADE_SECONDS if best else FULL_SECONDS)
            if reason in terminal or reason in ('unavailable', 'metadata'):
                break
            if profile == 'full' and reason in ('timeout', 'solver', 'network', 'temporary', 'runtime-unavailable'):
                downgrade = 'full-network' if reason == 'temporary' else (
                    reason if reason == 'runtime-unavailable' else f'full-{reason}')
    timing['total'] = elapsed_ms(start)
    if not best or (reason in terminal and 'error' in result):
        return {'error': result.get('error', 'YouTube did not offer compatible playback formats.'),
                'errorKind': result.get('errorKind', 'unavailable'),
                '_timing': timing}
    _, fmt, info, profile = best
    timing['selectedProfile'] = profile
    result = {**metadata(info), 'worker': YTDLP_VERSION, 'video': describe(fmt), 'audioFallback': False,
              'qualityDowngrade': '' if full_quality() else downgrade, '_timing': timing}
    if info.get('live_status') == 'is_live':
        result.update(live=True, live_kind='hls', duration=0,
                      candidates=[describe(f) for f in info['formats'] if inspect_live(f)])
    else:
        result['candidates'] = [describe(f) for f in info['formats'] if f.get('acodec') == 'none' and direct_stream(f)]
    return result


def timeout_request(_signum, _frame):
    raise MetadataDeadline()


def terminate_worker(signum, _frame):
    # Unwind yt-dlp's subprocess and temporary-file cleanup before exit.
    raise SystemExit(128 + signum)


def send(out, response, worker=None):
    encode = lambda value: json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(',', ':')).encode()
    body = encode(response)
    if len(body) > MAX_FRAME and worker is not None and 'info' in response:
        parts = encode(response.pop('info'))
        count = (len(parts) + INVENTORY_CHUNK - 1) // INVENTORY_CHUNK
        if count <= 16:
            worker.parts = parts
            body = encode({**response, 'parts': count,
                           'chunk': base64.b64encode(parts[:INVENTORY_CHUNK]).decode('ascii')})
    if len(body) > MAX_FRAME:
        body = b'{"error":"YouTube metadata is too large."}'
    out.write(struct.pack('>I', len(body)))
    out.write(body)
    out.flush()


def serve(worker):
    inp, out = sys.stdin.buffer, sys.stdout.buffer
    signal.signal(signal.SIGALRM, timeout_request)
    signal.signal(signal.SIGTERM, terminate_worker)
    # Only the framing layer can write to stdout.
    with contextlib.redirect_stdout(sys.stderr):
        send(out, {'ready': 1})
        while prefix := inp.read(4):
            if len(prefix) != 4:
                return
            size, = struct.unpack('>I', prefix)
            if not 0 < size <= MAX_FRAME:
                return
            body = inp.read(size)
            if len(body) != size:
                return
            response = worker.handle(json.loads(body))
            # Flat playlists are streamed in batches. Other requests each
            # return one frame; Rust pulls additional inventory chunks as needed.
            items = response.pop('items', None)
            if items is not None:
                response['_remaining'] = len(items)
            send(out, response, worker)
            if items is not None:
                for offset in range(0, len(items), PLAYLIST_BATCH):
                    send(out, {'items': items[offset:offset + PLAYLIST_BATCH]})


def main():
    parser = argparse.ArgumentParser(description='LineUp YouTube metadata worker (no media download)')
    parser.add_argument('--qjs', help='Path to a supported QuickJS executable')
    parser.add_argument('--inspect', metavar='VIDEO_ID', help='Print redacted video metadata for Philips 4K HDR capabilities')
    parser.add_argument('--prefer-fps', action='store_true', help='With --inspect, prioritize frame rate over resolution')
    parser.add_argument('--selftest', action='store_true', help='Check CPython, bundled EJS resources and the JS runtime offline')
    args = parser.parse_args()
    qjs = args.qjs or shutil.which('qjs')
    if args.selftest:
        from yt_dlp_ejs import version as ejs_version
        from yt_dlp_ejs.yt import solver
        import ssl
        import subprocess
        runtime = QuickJsRuntime(qjs).info if qjs else None
        if not runtime or not runtime.supported or not solver.core() or not solver.lib():
            parser.exit(1, 'QuickJS or the bundled EJS scripts are unavailable.\n')
        if subprocess.check_output([runtime.path, '-e', 'console.log(42)'], timeout=5).strip() != b'42':
            parser.exit(1, 'QuickJS did not execute the offline probe.\n')
        print(json.dumps({'python': sys.version.split()[0], 'tls': ssl.OPENSSL_VERSION, 'yt_dlp': YTDLP_VERSION,
                          'ejs': ejs_version, 'quickjs': runtime.version}))
        return
    worker = Worker(qjs)
    if args.inspect is not None:
        signal.signal(signal.SIGALRM, timeout_request)
        result = inspect_video(worker, {'id': args.inspect, 'prefer_fps': args.prefer_fps})
        print(json.dumps(result, indent=2, ensure_ascii=False))
        if 'error' in result or not result.get('video'):
            sys.exit(1)
    else:
        serve(worker)


if __name__ == '__main__':
    main()

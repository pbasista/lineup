import contextlib
import copy
import json
import os
import re
import struct
import sys
import time

from yt_dlp import utils
from yt_dlp.extractor.common import InfoExtractor
from yt_dlp.utils import DownloadError, LazyList, deprecation_warning


READY = b'LINEUP WORKER 1\n'
REQUEST = struct.Struct('>II')
RESPONSE = struct.Struct('>IBIIIQQQ')
WATCH_URL = re.compile(rb'https://www\.youtube\.com/watch\?v=[0-9A-Za-z_-]{11}(?:&t=[0-9]+(?:\.[0-9]+)?)?')
MAX_URL = 8192
MAX_OUTPUT = 6 * 1024 * 1024
MAX_DIAGNOSTICS = 128 * 1024
YTCFG_PATTERN = r'ytcfg\.set\s*\(\s*({.+?})\s*\)\s*;'
YTCFG_START = re.compile(r'ytcfg\.set\s*\(\s*{')
YTCFG_END = re.compile(r'\s*\)\s*;')
MAX_YTCFG_SCAN = 1024 * 1024
TIMEDTEXT = ('https://www.youtube.com/api/timedtext?', '/api/timedtext?')
TRANSLATION_LANG = re.compile(r'[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*')
TLANG_PARAM = re.compile(r'(?<=[?&])tlang=([^&#]*)')


class Diagnostics:
    encoding = 'utf-8'

    def __init__(self):
        self.data = bytearray()
        self.overflow = False

    def write(self, text):
        if not self.overflow:
            remaining = MAX_DIAGNOSTICS - len(self.data)
            if len(text) > remaining:
                self.overflow = True
            else:
                encoded = text.encode(self.encoding, 'replace')
                if len(encoded) > remaining:
                    self.overflow = True
                else:
                    self.data.extend(encoded)
        return len(text)

    def flush(self):
        pass


def projection(template, prefix):
    if not template.startswith(prefix) or not template.endswith('})j'):
        raise ValueError('unsupported projection')
    fields = template[len(prefix):-3].split(',')
    if not all(field.isidentifier() for field in fields):
        raise ValueError('unsupported projection fields')
    return fields


def select(info, fields):
    return {field: value for field in fields if (value := info.get(field)) is not None}


def json_default(obj):
    # Match yt-dlp's output template conversion, including lazy fragments.
    return list(obj) if isinstance(obj, (set, LazyList)) else repr(obj)


def ytcfg_capture(webpage):
    # Find the same first, shortest match as yt-dlp's single-line regex.
    # Scan for closing braces in C, rather than backtracking over every byte
    # of the watch page's large inline config.
    marker = webpage.find('ytcfg.set')
    if marker < 0:
        return '{}'
    limit = marker + MAX_YTCFG_SCAN
    opening = YTCFG_START.match(webpage, marker, limit)
    if opening is None:
        return None
    start = opening.end() - 1
    newline = webpage.find('\n', start, limit)
    end = limit if newline < 0 else newline
    closing = start + 1  # .+? requires at least one character inside the braces.
    while (closing := webpage.find('}', closing + 1, end)) >= 0:
        if webpage.startswith(');', closing + 1) or YTCFG_END.match(webpage, closing + 1, limit):
            return webpage[start:closing + 1]
    return None


def fast_ytcfg_search(search):
    def search_regex(pattern, string, name, *args, **kwargs):
        if (pattern == YTCFG_PATTERN and type(string) is str and name == 'ytcfg'
                and not args and kwargs == {'default': '{}'}):
            if (value := ytcfg_capture(string)) is not None:
                return value
        return search(pattern, string, name, *args, **kwargs)

    return search_regex


def caption_queries(update):
    last_key = template = None

    def update_query(*args, **kwargs):
        nonlocal last_key, template
        if len(args) != 2 or kwargs:
            return update(*args, **kwargs)
        url, query = args
        if type(url) is not str or type(query) is not dict or not url.startswith(TIMEDTEXT):
            return update(url, query)
        language = query.get('tlang')
        if type(language) is not str or not TRANSLATION_LANG.fullmatch(language) or query.get('fmt') != 'vtt':
            return update(url, query)

        # Only the translation changes. Keep key order, and avoid retaining a
        # mutable query value. An empty list is yt-dlp's way to remove xosf.
        fixed = []
        for key, value in query.items():
            if key == 'tlang':
                value = None
            elif type(value) is list and not value:
                value = ()
            elif type(value) is not str:
                return update(url, query)
            fixed.append((key, value))
        key = (url, fixed)
        if key == last_key and template is not None:
            prefix, suffix = template
            return prefix + language + suffix

        # Have upstream parse and serialize the query, preserving the position
        # of tlang, all repeated/escaped signature fields and the fragment.
        result = update(url, query)
        last_key, template = key, None
        if result.startswith(TIMEDTEXT):
            end = result.find('#')
            end = len(result) if end < 0 else end
            match = TLANG_PARAM.search(result, 0, end)
            if (match is not None and match[1] == language
                    and TLANG_PARAM.search(result, match.end(), end) is None):
                template = result[:match.start(1)], result[match.end(1):]
        return result

    return update_query


def media_queries(parse):
    last_url = last_query = None

    def parse_query(url, *args, **kwargs):
        nonlocal last_url, last_query
        if args or kwargs or type(url) is not str or '.googlevideo.com/videoplayback?' not in url:
            return parse(url, *args, **kwargs)
        # The format extractor checks xtags and the n challenge in separate
        # passes over the same signed URL. Return independent mutable values.
        if url == last_url:
            return {key: values.copy() for key, values in last_query.items()}
        parsed = parse(url)
        if type(parsed) is dict:
            snapshot = {}
            for key, values in parsed.items():
                if type(values) is not list:
                    break
                snapshot[key] = values.copy()
            else:
                last_url, last_query = url, snapshot
        return parsed

    return parse_query


@contextlib.contextmanager
def fast_youtube_queries(youtube):
    # These are imports in YoutubeIE's module, not global urllib hooks. Leave
    # other extractors, the request director and direct CLI processes alone.
    namespace = getattr(youtube._real_extract, '__globals__', {})
    original = {}
    try:
        for name, optimize in (('update_url_query', caption_queries), ('parse_qs', media_queries)):
            helper = namespace.get(name)
            if callable(helper) and helper is getattr(utils, name, None):
                original[name] = helper
                namespace[name] = optimize(helper)
        yield
    finally:
        namespace.update(original)


class Worker:
    def __init__(self, ydl, proxy_url):
        self.ydl = ydl
        metadata, formats = ydl.params['forceprint']['video']
        self.metadata = projection(metadata, '%(.{')
        self.formats = projection(formats, '%(formats.:.{')
        # Do not let a cached director keep the unauthenticated bootstrap proxy.
        if '_request_director' in vars(ydl):
            raise RuntimeError('request director initialized too early')
        ydl.params['proxy'] = proxy_url
        vars(ydl).pop('proxies', None)

        youtube = self.youtube = ydl.get_info_extractor('Youtube')
        youtube.initialize()
        youtube.suitable('https://www.youtube.com/watch?v=___________')
        # Preserve every caption language, but do not generate representations
        # that LineUp cannot play.
        formats = getattr(youtube, '_SUBTITLE_FORMATS', None)
        if isinstance(formats, (tuple, list)) and 'vtt' in formats:
            youtube._SUBTITLE_FORMATS = ('vtt',)
        youtube._search_regex = fast_ytcfg_search(youtube._search_regex)
        # Heatmaps describe popularity, not scenes. LineUp projects storyboard
        # formats for scenes and has no use for the separate heatmap traversal.
        if 'heatmap' not in self.metadata and callable(getattr(youtube, '_extract_heatmap', None)):
            youtube._extract_heatmap = lambda data: None
        self.cookies = tuple(map(copy.copy, ydl.cookiejar))
        _ = ydl._request_director

        # Keep the CLI's actual simulation, selection, normalization and error
        # handling. Only replace its presentation layer: _forceprint renders
        # tables of all captions/formats and evaluates two generic templates
        # even though we only need one projection of the processed result.
        if not callable(ydl._forceprint):
            raise RuntimeError('unsupported print hook')
        ydl._forceprint = self.capture
        self.stderr = ydl._out_files.error
        self.diagnostics = Diagnostics()
        # Verify the per-request reset is supported before accepting a URL.
        self.reset()
        self.profile = os.getenv('LINEUP_PROFILE') == '1'
        self.calls = self.urlopen_ns = 0
        if self.profile:
            urlopen = ydl.urlopen

            def timed_urlopen(*args, **kwargs):
                started = time.monotonic_ns()
                try:
                    return urlopen(*args, **kwargs)
                finally:
                    self.calls += 1
                    self.urlopen_ns += time.monotonic_ns() - started

            ydl.urlopen = timed_urlopen

    def capture(self, key, info):
        if key == 'video' and info is not None:
            if self.info is not None:
                raise RuntimeError('multiple video results')
            self.info = select(info, self.metadata)
            self.info['formats'] = [select(fmt, self.formats) for fmt in info.get('formats') or ()]
        return info

    def reset(self):
        ydl = self.ydl
        ydl._download_retcode = ydl._num_downloads = ydl._num_videos = ydl._playlist_level = 0
        ydl._playlist_urls.clear()
        ydl._printed_messages.clear()
        ydl._first_webpage_request = True
        deprecations = getattr(deprecation_warning, '_cache', None)
        if isinstance(deprecations, set):
            deprecations.clear()
        for ie in ydl._ies_instances.values():
            ie._printed_messages.clear()
        # The request director shares this jar with its handlers. Reset its
        # contents, not the object, so no remote cookies cross requests.
        jar = ydl.cookiejar
        jar.clear()
        for cookie in self.cookies:
            jar.set_cookie(copy.copy(cookie))
        for name in ('_code_cache', '_player_cache'):
            cache = getattr(self.youtube, name, None)
            if isinstance(cache, dict):
                cache.clear()
        self.info = None

    def exchange(self, output, sequence, url, recovery):
        ydl = self.ydl
        # Both profiles use direct formats without a JS runtime. Restore the
        # normal profile on the next request, even if recovery failed.
        ydl.params['extractor_args']['youtube']['player_client'] = [
            'ios_producer' if recovery else 'visionos']
        ydl.params['extractor_retries'] = 0 if recovery else 1
        ydl.params['ignore_no_formats_error'] = recovery
        diagnostics = self.diagnostics
        ydl._out_files.error = diagnostics
        self.calls = self.urlopen_ns = 0
        started = time.monotonic_ns() if self.profile else 0
        cpu = time.process_time_ns() if self.profile else 0
        encoded = b''
        try:
            with contextlib.redirect_stderr(diagnostics):
                try:
                    with fast_youtube_queries(self.youtube):
                        status = int(bool(ydl.download([url])))
                except DownloadError:
                    status = 1
                if status == 0:
                    if self.info is None:
                        status = 1
                    else:
                        text = json.dumps(self.info, default=json_default, separators=(',', ':'), allow_nan=False)
                        if len(text) <= MAX_OUTPUT:
                            encoded = text.encode('ascii')
                        else:
                            status = 2
                        del text
        finally:
            ydl._out_files.error = self.stderr
            self.reset()
        if diagnostics.overflow:
            status = 2
        if status == 2:
            encoded = b''
            diagnostics.data.clear()
        elapsed_ns = time.monotonic_ns() - started if self.profile else 0
        cpu_ns = time.process_time_ns() - cpu if self.profile else 0
        output.write(RESPONSE.pack(
            sequence, status, len(encoded), len(diagnostics.data),
            self.calls, self.urlopen_ns, elapsed_ns, cpu_ns))
        output.write(encoded)
        output.write(diagnostics.data)
        output.flush()
        diagnostics.data.clear()
        diagnostics.overflow = False


class LineUpInputIE(InfoExtractor):
    IE_NAME = 'lineup:input'
    _VALID_URL = r'lineup:input$'
    _GEO_BYPASS = False

    def _real_extract(self, _):
        # Only the reserved descriptor can emit protocol bytes. Raw stderr
        # goes to /dev/null and yt-dlp diagnostics use the bounded capture.
        output = os.fdopen(os.dup(sys.stdout.fileno()), 'wb')
        os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
        try:
            source = sys.stdin.buffer
            length, = struct.unpack('>H', source.read(2))
            if not 0 < length <= 256:
                os._exit(1)
            proxy_url = source.read(length)
            if len(proxy_url) != length:
                os._exit(1)
            worker = Worker(self._downloader, proxy_url.decode('ascii'))
            output.write(READY)
            output.flush()
            sequence = 0
            while True:
                header = source.read(REQUEST.size)
                if not header:
                    os._exit(0)
                number, length = REQUEST.unpack(header)
                if number != sequence + 1 or not 0 < length <= MAX_URL:
                    os._exit(1)
                url = source.read(length)
                commit = source.read(1)
                if commit not in (b'\xa5', b'\xa6') or not WATCH_URL.fullmatch(url):
                    os._exit(1)
                sequence = number
                worker.exchange(output, sequence, url.decode('ascii'), commit == b'\xa6')
        except Exception:
            # A partial or unexpected exchange is never recoverable in-place.
            # Do not send debugging output that could contain a signed URL.
            os._exit(1)

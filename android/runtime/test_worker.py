from collections import OrderedDict
from email.message import Message
import io
import json
from pathlib import Path
import runpy
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import urllib.request
import urllib.response


worker = runpy.run_path(str(Path(__file__).with_name('worker.py')))
ID = 'abcdefghijk'
AVC = [60, 60, 60, 60, 60, 0, 0]
HLS_PLAYLIST = 'https://manifest.googlevideo.com/api/manifest/hls_playlist'
HLS_MASTER = 'https://manifest.googlevideo.com/api/manifest/hls_variant/index.m3u8'


def video(itag, width, height, fps, codec, note=''):
    return {'format_id': itag, 'url': f'https://r1.googlevideo.com/videoplayback?itag={itag}',
            'protocol': 'https', 'ext': 'mp4', 'acodec': 'none', 'vcodec': codec,
            'width': width, 'height': height, 'fps': fps, 'format_note': note}


def hls(itag, height=720, **fields):
    width = {1080: 1920, 720: 1280, 480: 854}[height]
    return {**video(itag, width, height, 30, 'avc1.640028'),
            'url': f'{HLS_PLAYLIST}/itag/{itag}/index.m3u8?sig=private-test-marker',
            'protocol': 'm3u8_native', 'acodec': 'mp4a.40.2', **fields}


class InventoryWorker:
    qjs = True

    def __init__(self, *, live_status=None, availability='public', **profiles):
        self.profiles = profiles
        self.live_status = live_status
        self.availability = availability
        self.attempts = []
        self.verifications = []

    def inventory_rpc(self, request, id, start):
        profile = request['profile']
        self.attempts.append((profile, request['budgetMs']))
        return {'info': {'id': id, 'title': 'Fixture', 'duration': 120, 'availability': self.availability,
                         'live_status': self.live_status, 'formats': self.profiles[profile]}, '_timing': {}}

    def verify(self, request, start):
        self.verifications.append(request)
        return {'status': 200}


class FrameRatePolicy(unittest.TestCase):
    def test_prefers_playable_nominal_rate_before_hdr_and_resolution(self):
        formats = [video('337', 3840, 2160, 30, 'vp09.02.51.10', 'HDR10'),
                   video('339', 3840, 2160, 59.94, 'vp09.02.51.10', 'HDR10'),
                   video('137', 1920, 1080, 60, 'avc1.640028')]
        for prefer_fps, hdr_cap, expected in ((False, 30, '337'), (True, 30, '137'), (True, 59.94, '339')):
            with self.subTest(prefer_fps=prefer_fps, hdr_cap=hdr_cap):
                fixture = InventoryWorker(fast=formats)
                result = worker['inspect_video'](fixture, {
                    'id': ID, 'prefer_fps': prefer_fps,
                    'caps': {'hdr10': True, 'avc': AVC, 'vp9-10': [30] * 6 + [hdr_cap]},
                })
                self.assertEqual(result['video']['format'], expected)
                self.assertEqual(result['qualityDowngrade'], '')
                self.assertEqual([profile for profile, _ in fixture.attempts], ['fast'])

    def test_preserves_sdr_and_resolution_caps(self):
        formats = [video('337', 3840, 2160, 60, 'vp09.02.51.10', 'HDR10'),
                   video('315', 3840, 2160, 59.94, 'vp09.00.51.08'),
                   video('137', 1920, 1080, 60, 'avc1.640028')]
        for limit, expected in ((0, '315'), (1080, '137')):
            with self.subTest(limit=limit):
                fixture = InventoryWorker(fast=formats)
                result = worker['inspect_video'](fixture, {
                    'id': ID, 'prefer_fps': True, 'maxHeight': limit,
                    'caps': {'hdr10': False, 'hlg': False, 'avc': AVC, 'vp9': [60] * 7, 'vp9-10': [60] * 7},
                })
                self.assertEqual(result['video']['format'], expected)
                self.assertFalse(result['video']['hdr'])
                self.assertEqual([profile for profile, _ in fixture.attempts], ['fast'])

    def test_inspect_does_not_wait_for_unoffered_hevc_or_uhd_avc(self):
        caps = {'avc': [60] * 6 + [30], 'vp9': [30] * 7, 'hevc-10': [60] * 6 + [32], 'hdr10': True}
        hd = video('299', 1920, 1080, 60, 'avc1.64002a')
        uhd = video('313', 3840, 2160, 24, 'vp9')
        for prefer_fps, fmt in ((True, hd), (False, uhd)):
            fixture = InventoryWorker(fast=[fmt])
            result = worker['inspect_video'](fixture, {'id': ID, 'caps': caps, 'prefer_fps': prefer_fps})
            self.assertEqual(result['video']['format'], fmt['format_id'])
            self.assertEqual(result['qualityDowngrade'], '')
            self.assertEqual([profile for profile, _ in fixture.attempts], ['fast'])

    def test_inspect_accepts_ntsc_hdr_as_full_quality_alongside_integer_sdr(self):
        fixture = InventoryWorker(fast=[video('299', 1920, 1080, 60, 'avc1.64002a'),
                                        video('337', 3840, 2160, 59.94, 'vp09.02.51.10', 'HDR10')])
        result = worker['inspect_video'](fixture, {'id': ID})
        self.assertEqual(result['video']['format'], '337')
        self.assertEqual(result['qualityDowngrade'], '')
        self.assertEqual([profile for profile, _ in fixture.attempts], ['fast'])

    def test_upgrades_reduced_inventory_without_probing_complete_30_fps(self):
        request = {'id': ID, 'prefer_fps': True, 'caps': {'avc': AVC}}
        for width, height, expect_upgrade in ((1280, 720, True), (1920, 1080, False)):
            with self.subTest(height=height):
                fixture = InventoryWorker(fast=[video('136', width, height, 30, 'avc1.640028')],
                                          full=[video('137', 1920, 1080, 60, 'avc1.640028')])
                result = worker['inspect_video'](fixture, request)
                self.assertEqual(result['video']['fps'], 60 if expect_upgrade else 30)
                self.assertEqual(result['qualityDowngrade'], '')
                profiles = [profile for profile, _ in fixture.attempts]
                self.assertEqual(profiles, ['fast', 'full'] if expect_upgrade else ['fast'])
                if expect_upgrade:
                    self.assertLessEqual(fixture.attempts[-1][1], worker['FULL_UPGRADE_SECONDS'] * 1000)


class BroadcastInspect(unittest.TestCase):
    def test_selects_compatible_muxed_hls_without_probing_or_exposing_urls(self):
        fixture = InventoryWorker(live_status='is_live', fast=[
            video('137', 1920, 1080, 30, 'avc1.640028'),
            hls('96', 1080), hls('95', 720, acodec='none'), hls('94', 480),
        ])
        inspected = worker['inspect_video'](fixture, {'id': ID, 'maxHeight': 720})
        self.assertEqual(inspected['video']['format'], '94')
        self.assertEqual((inspected['live'], inspected['live_kind'], inspected['duration']), (True, 'hls', 0))
        self.assertNotIn('private-test-marker', json.dumps(inspected))
        self.assertEqual([profile for profile, _ in fixture.attempts], ['fast'])
        self.assertEqual(fixture.verifications, [])

    def test_reports_broadcast_without_compatible_muxed_stream(self):
        formats = [hls('95', acodec='none')]
        fixture = InventoryWorker(live_status='is_live', fast=formats, full=formats, recovery=formats)
        result = worker['inspect_video'](fixture, {'id': ID})
        self.assertEqual(result['error'], worker['LIVE_UNAVAILABLE'])
        self.assertNotIn('video', result)
        self.assertEqual(fixture.verifications, [])

    def test_rejects_upcoming_and_unknown_access_and_keeps_restriction_diagnostics(self):
        for status, availability, error in (
                ('is_upcoming', 'public', worker['LIVE_UNAVAILABLE']),
                ('post_live', 'public', worker['LIVE_UNAVAILABLE']),
                ('is_live', None, worker['LIVE_UNAVAILABLE']),
                ('is_live', 'subscriber_only', worker['RESTRICTED_ERROR'])):
            with self.subTest(status=status, availability=availability):
                fixture = InventoryWorker(live_status=status, availability=availability, fast=[hls('95')])
                result = worker['inspect_video'](fixture, {'id': ID})
                self.assertEqual(result['error'], error)
                self.assertNotIn('video', result)
                self.assertEqual(fixture.verifications, [])


class ExtractorInventory(unittest.TestCase):
    def setUp(self):
        self.instance = worker['Worker'](None)
        fixture = self
        self.status = 'not_live'
        self.manifest_fixture = False
        self.sponsors = []
        self.instance.sponsor = SimpleNamespace(start=self.sponsors.append)
        ie = type(self.instance.fast.get_info_extractor('Youtube'))

        class OfflineYoutubeIE(ie):
            @classmethod
            def ie_key(cls):
                return ie.ie_key()

            def _real_extract(self, url):
                id = self._match_id(url)
                if id != ID:
                    return self.url_result(f'https://www.youtube.com/watch?v={ID}', self.ie_key())
                if fixture.manifest_fixture:
                    *formats, _ = self._extract_formats_and_subtitles(id, (), {}, fixture.status, 120)
                    if fixture.status == 'is_upcoming':
                        self.raise_no_formats('This live event will begin shortly', expected=True)
                else:
                    fmt = video('137/hd', 1920, 1080, 60, 'avc1.640028')
                    fmt.pop('protocol')
                    fmt['http_headers'] = {'Referer': 'https://www.youtube.com/'}
                    fmt['cookies'] = 'ticket=private-test-marker; Domain=.googlevideo.com; Path=/; Secure'
                    drm = {**video('337', 3840, 2160, 60, 'vp09.02.51.10', 'HDR10'), 'has_drm': True}
                    formats = [fmt, drm]
                return {'id': id, 'title': 'Fixture', 'duration': 120, 'availability': 'public',
                        'live_status': fixture.status, 'formats': formats,
                        'subtitles': {'en': [{'url': 'https://www.youtube.com/captions.vtt', 'name': 'English'}]}}

        self.instance.fast.add_info_extractor(OfflineYoutubeIE())

    def inventory(self, id=ID, **options):
        return self.instance.handle({'op': 'inventory', 'profile': 'fast', 'id': id,
                                     'budgetMs': 1000, **options})

    def test_inventory_preserves_yt_dlp_normalization(self):
        info = self.inventory()['info']
        self.assertEqual(info['id'], ID)
        self.assertEqual(info['live_status'], 'not_live')
        self.assertEqual([fmt['format_id'] for fmt in info['formats']], ['137_hd'])
        fmt = info['formats'][0]
        self.assertEqual(fmt['protocol'], 'https')
        self.assertEqual(fmt['http_headers']['Referer'], 'https://www.youtube.com/')
        self.assertTrue(fmt['http_headers']['User-Agent'])
        self.assertNotIn('private-test-marker', json.dumps(info))
        self.assertEqual(info['subtitles']['en'], [
            {'ext': 'vtt', 'url': 'https://www.youtube.com/captions.vtt', 'name': 'English'},
        ])

    def test_redirect_preserves_resolved_identity_without_caching_under_requested_id(self):
        requested = 'zyxwvutsrqp'
        self.assertEqual(self.inventory(requested)['info']['id'], ID)
        self.assertEqual(self.inventory(requested, cacheOnly=True)['reason'], 'uncached')

    def test_hls_is_extracted_once_only_for_ongoing_broadcasts(self):
        self.manifest_fixture = True
        extractions, fetched = [], []

        def upstream_formats(ie, id, _responses, _urls, status, _duration):
            extractions.append(status)
            yield video('137', 1920, 1080, 30, 'avc1.640028')
            if 'hls' not in ie._configuration_arg('skip'):
                for url in (HLS_MASTER, 'https://googlevideo.com.evil.invalid/manifest.m3u8'):
                    formats, _ = ie._extract_m3u8_formats_and_subtitles(url, id, 'mp4', live=status == 'is_live')
                    yield from formats
            yield {}

        def manifest(_ie, url, *_args, **_kwargs):
            fetched.append(url)
            audio = hls('233', vcodec='none')
            for field in ('acodec', 'width', 'height'):
                del audio[field]
            return [hls('95', http_headers={'Referer': 'https://www.youtube.com/', 'Authorization': 'private-marker'}),
                    audio], {}

        base = worker['YoutubeIE']
        with (patch.object(base, '_extract_formats_and_subtitles', upstream_formats),
              patch.object(base, '_extract_m3u8_formats_and_subtitles', manifest)):
            self.status = 'is_live'
            response = self.inventory(sponsor=True)
            self.assertEqual(response['recentProfiles'], [])
            info = response['info']
            self.assertEqual((info['live_status'], info['title'], info['duration']), ('is_live', 'Fixture', 0))
            formats = {fmt['format_id']: fmt for fmt in info['formats']}
            self.assertEqual(set(formats), {'95', '233'})
            self.assertEqual(formats['95']['http_headers']['Referer'], 'https://www.youtube.com/')
            self.assertNotIn('private-marker', json.dumps(info))
            self.assertEqual(formats['233']['vcodec'], 'none')
            self.assertNotIn('acodec', formats['233'])
            self.assertEqual(info['subtitles'], {})
            self.assertEqual(self.inventory(cacheOnly=True)['reason'], 'uncached')
            self.assertEqual(self.sponsors, [])
            self.assertEqual(extractions, ['is_live'])
            self.assertEqual(fetched, [HLS_MASTER])

            self.status = 'is_upcoming'
            upcoming = self.inventory(sponsor=True)
            self.assertEqual((upcoming['reason'], upcoming['error']), ('unsupported', worker['LIVE_UNAVAILABLE']))
            self.assertNotIn('info', upcoming)
            self.assertEqual(self.sponsors, [])

            self.status = 'not_live'
            self.assertEqual(self.inventory(sponsor=True)['info']['formats'][0]['format_id'], '137')
            self.assertEqual(extractions, ['is_live', 'is_upcoming', 'not_live'])
            self.assertEqual(fetched, [HLS_MASTER])
            self.assertEqual(self.sponsors, [ID])

    def test_projection_rejects_non_media_and_restricted_hls(self):
        public = {'id': ID, 'title': 'Fixture', 'live_status': 'is_live', 'availability': 'public',
                  'formats': [hls('95'), hls('1', url=HLS_MASTER), hls('2', has_drm='maybe'),
                              hls('3', is_from_start=True), hls('4', url=hls('95')['url'] + '#fragment'),
                              hls('5', url=hls('95')['url'].replace('https:', 'http:')),
                              hls('6', url=hls('95')['url'].replace('manifest.', 'manifest.googlevideo.com@')),
                              hls('7', fragments=[{'url': 'https://manifest.googlevideo.com/segment'}])]}
        project = worker['project_inventory']
        self.assertEqual([f['format_id'] for f in project(public)['formats']], ['95'])
        for fields in ({'availability': None}, {'availability': 'private'}, {'age_limit': 18},
                       {'has_drm': True}, {'live_status': 'is_upcoming'}):
            with self.subTest(fields=fields):
                self.assertEqual(project({**public, **fields})['formats'], [])


class InventoryFailures(unittest.TestCase):
    SENSITIVE = 'https://r1.googlevideo.com/videoplayback?sig=private-test-marker'
    INFO = {'id': ID, 'title': 'Fixture', 'duration': 120, 'availability': 'public',
            'formats': [video('137', 1920, 1080, 60, 'avc1.640028')]}

    def fixture(self, outcome, warning=None):
        instance = worker['Worker'].__new__(worker['Worker'])
        instance.logger = worker['QuietLogger']()
        instance.recent = OrderedDict()
        instance.full = instance.qjs = None

        def extract(*_args, **_kwargs):
            if warning:
                instance.logger.warning(f'[youtube] {ID}: {warning} {self.SENSITIVE}')
            if isinstance(outcome, BaseException):
                raise outcome
            return outcome

        instance.fast = SimpleNamespace(extract_info=extract)
        return instance

    def inventory(self, instance, **options):
        return instance.handle({'op': 'inventory', 'profile': 'fast', 'id': ID,
                                'budgetMs': 1000, **options})

    def test_partial_sign_in_and_drm_warnings_keep_public_inventory_cacheable(self):
        for warning, reason in (
                ('One or more player clients are being asked to sign in; some formats may be missing.',
                 'client-sign-in'),
                ('Some tv client https formats have been skipped as they are DRM protected.', 'format-drm')):
            with self.subTest(warning=reason):
                instance = self.fixture(self.INFO, warning)
                result = self.inventory(instance)
                self.assertEqual(result['info']['formats'][0]['format_id'], '137')
                self.assertEqual(result['_timing']['fastExtractWarning'], reason)
                self.assertNotIn(self.SENSITIVE, json.dumps(result))
                cached = self.inventory(instance, cacheOnly=True)
                self.assertEqual(cached['info']['formats'][0]['format_id'], '137')
                self.assertNotIn('fastExtractWarning', cached['_timing'])

    def test_item_wide_restriction_warning_prevents_returning_or_caching_inventory(self):
        for info, warning, diagnostic in (
                (self.INFO, 'This video is age-restricted; some formats may be missing.', 'age-gated'),
                ({**self.INFO, 'formats': []},
                 'This video is DRM protected and only images are available for download.', 'drm-only')):
            with self.subTest(diagnostic=diagnostic):
                instance = self.fixture(info, warning)
                result = self.inventory(instance)
                self.assertEqual((result['reason'], result['errorKind']), ('restricted', 'access'))
                self.assertEqual(result['_timing']['fastExtractWarning'], diagnostic)
                self.assertEqual(self.inventory(instance, cacheOnly=True)['reason'], 'uncached')

    def test_optional_http_refusal_is_not_a_global_challenge(self):
        warning = 'Unable to download API page: HTTP Error 403: Forbidden'
        public = self.inventory(self.fixture(self.INFO, warning))
        self.assertEqual(public['info']['formats'][0]['format_id'], '137')
        self.assertEqual(public['_timing']['fastExtractStatus'], 403)
        failure = self.inventory(self.fixture(worker['DownloadError']('Failed to extract any player response'), warning))
        self.assertEqual((failure['reason'], failure['errorKind']), ('http-rejected', 'rejected'))
        self.assertEqual(failure['_timing']['fastExtractStatus'], 403)
        self.assertNotIn(self.SENSITIVE, json.dumps(failure))

    def test_observed_rate_limit_is_not_ignored_when_an_optional_request_failed(self):
        warning = 'Unable to download API page: HTTP Error 429: Too Many Requests'
        result = self.inventory(self.fixture(self.INFO, warning))
        self.assertEqual((result['reason'], result['errorKind']), ('rate', 'access'))
        self.assertNotIn('info', result)
        self.assertEqual(result['_timing']['fastExtractStatus'], 429)

    def test_final_playability_reason_is_redacted_and_specific(self):
        for message, reason in (
                ('Sign in to confirm you’re not a bot. See', 'verification'),
                ('Video unavailable. YouTube is requiring a captcha challenge before playback.', 'verification'),
                ('Video unavailable. Please sign in to confirm your age.', 'restricted'),
                ('This video is private.', 'restricted'),
                ('This video is DRM protected.', 'restricted'),
                ("This content isn’t available, try again later.", 'rate'),
                ('Video unavailable; for other items you can sign in. See', 'unavailable')):
            with self.subTest(message=message):
                error = worker['DownloadError'](f'ERROR: [youtube] {ID}: {message} {self.SENSITIVE}')
                result = self.inventory(self.fixture(error))
                self.assertEqual(result['reason'], reason)
                self.assertNotIn(self.SENSITIVE, json.dumps(result))
                self.assertNotIn('fastExtractStatus', result['_timing'])

    def test_wrapped_status_classifies_metadata_transport_not_media(self):
        for status, reason, kind in ((401, 'http-rejected', 'rejected'), (403, 'http-rejected', 'rejected'),
                                     (429, 'rate', 'access'), (451, 'restricted', 'access'),
                                     (408, 'temporary', 'network'), (503, 'temporary', 'network')):
            with self.subTest(status=status):
                http = worker['HTTPError'](SimpleNamespace(status=status, reason=self.SENSITIVE))
                extractor = worker['ExtractorError']('Unable to download player response', cause=http)
                wrapped = worker['DownloadError']('error occurred', (type(extractor), extractor, None))
                result = self.inventory(self.fixture(wrapped))
                self.assertEqual((result['reason'], result['errorKind']), (reason, kind))
                self.assertEqual(result['_timing']['fastExtractStatus'], status)
                self.assertNotIn(self.SENSITIVE, json.dumps(result))

    def test_tls_failure_is_not_a_temporary_extraction_failure(self):
        result = self.inventory(self.fixture(worker['SSLError'](self.SENSITIVE)))
        self.assertEqual((result['reason'], result['errorKind']), ('metadata', 'network'))
        self.assertNotIn(self.SENSITIVE, json.dumps(result))

    def test_solver_warning_does_not_make_an_unavailable_item_retryable(self):
        for message, reason in (('This video has been removed.', 'unavailable'),
                                ('No video formats found!', 'solver')):
            with self.subTest(message=message):
                error = worker['DownloadError'](f'ERROR: [youtube] {ID}: {message}')
                result = self.inventory(self.fixture(error, 'Signature solving failed.'))
                self.assertEqual(result['reason'], reason)

    def test_advisory_sign_in_does_not_mask_a_deadline(self):
        result = self.inventory(self.fixture(worker['MetadataDeadline'](),
                                             'One or more player clients are being asked to sign in; some formats may be missing.'))
        self.assertEqual(result['reason'], 'timeout')
        self.assertEqual(result['_timing']['fastExtractWarning'], 'client-sign-in')


class StreamHeadFailures(unittest.TestCase):
    URL = 'https://r1.googlevideo.com/videoplayback'

    def verify(self, responses):
        requests = []
        replies = iter(responses)

        class OfflineTransport(urllib.request.BaseHandler):
            def https_open(_transport, request):
                self.assertEqual(request.get_method(), 'HEAD')
                requests.append(request.full_url)
                reply = next(replies)
                if isinstance(reply, BaseException):
                    raise reply
                status, fields = reply
                headers = Message()
                for name, value in fields.items():
                    headers[name] = value
                response = urllib.response.addinfourl(io.BytesIO(), headers, request.full_url, status)
                response.msg = 'test response'
                return response

        opener = urllib.request.OpenerDirector()
        for handler in (OfflineTransport(), worker['NoRedirect'](),
                        urllib.request.HTTPDefaultErrorHandler(), urllib.request.HTTPErrorProcessor()):
            opener.add_handler(handler)
        result = worker['Worker'].verify(SimpleNamespace(media=opener),
                                         {'url': self.URL, 'headers': {}, 'budgetMs': 35000},
                                         time.monotonic())
        return result, requests

    def test_follows_google_video_head_chains_through_the_last_allowed_hop(self):
        for hops in (3, 6, 10):
            with self.subTest(hops=hops):
                targets = [f'https://r{hop + 1}.googlevideo.com/videoplayback?hop={hop}'
                           for hop in range(1, hops + 1)]
                result, requests = self.verify([(302, {'Location': target}) for target in targets]
                                               + [(200, {'Content-Type': 'video/mp4'})])
                self.assertEqual(result, {'status': 200, 'reason': None, 'redirects': hops})
                self.assertEqual(requests, [self.URL, *targets])

    def test_redirect_limit_distinguishes_valid_and_unsafe_next_hops(self):
        redirects = [(302, {'Location': f'?hop={hop}'}) for hop in range(1, 11)]
        for next_hop, reason in (('?hop=11', 'stream-rejected'),
                                 ('https://untrusted.example/videoplayback', 'unavailable')):
            with self.subTest(next_hop=next_hop):
                result, requests = self.verify(redirects + [(302, {'Location': next_hop})])
                self.assertEqual(result, {'status': 302, 'reason': reason, 'redirects': 10})
                self.assertEqual(requests, [self.URL, *(self.URL + f'?hop={hop}' for hop in range(1, 11))])

    def test_detects_cycle_without_repeating_the_request(self):
        result, requests = self.verify([
            (307, {'Location': '?hop=1'}),
            (302, {'Location': 'https://R1.googlevideo.com:443/videoplayback#fragment'}),
        ])
        self.assertEqual(result, {'status': 302, 'reason': 'stream-rejected', 'redirects': 1})
        self.assertEqual(requests, [self.URL, self.URL + '?hop=1'])

    def test_invalid_redirects_are_not_followed_or_renewed(self):
        for location in (None, '', 'http://r1.googlevideo.com/videoplayback',
                         '//googlevideo.com.untrusted.example/videoplayback',
                         'https://user@r1.googlevideo.com/videoplayback',
                         'https://r1.googlevideo.com:8443/videoplayback',
                         'https://r1%00.googlevideo.com/videoplayback',
                         'https://[broken/videoplayback', 'https:///videoplayback',
                         'https://r1.googlevideo.com/video\tplayback'):
            with self.subTest(location=location):
                fields = {} if location is None else {'Location': location}
                result, requests = self.verify([(302, fields)])
                self.assertEqual(result, {'status': 302, 'reason': 'unavailable'})
                self.assertEqual(requests, [self.URL])

    def test_http_refusals_do_not_all_renew_the_signed_url(self):
        for status, fields, reason in (
                (403, {}, 'stream-rejected'), (404, {}, 'stream-rejected'), (410, {}, 'stream-rejected'),
                (403, {'WWW-Authenticate': 'Bearer'}, 'http-rejected'),
                (403, {'Retry-After': '60'}, 'rate'),
                (302, {'Location': '?hop=1', 'WWW-Authenticate': 'Bearer'}, 'http-rejected'),
                (307, {'Location': '?hop=1', 'Retry-After': '60'}, 'rate'),
                (401, {}, 'http-rejected'), (429, {}, 'rate'), (451, {}, 'restricted'), (503, {}, 'network')):
            with self.subTest(status=status, fields=fields):
                result, requests = self.verify([(status, fields)])
                self.assertEqual(result, {'status': status, 'reason': reason})
                self.assertEqual(requests, [self.URL])

    def test_mid_chain_deadline_is_terminal(self):
        result, requests = self.verify([(302, {'Location': '?hop=1'}), worker['MetadataDeadline']()])
        self.assertEqual(result, {'reason': 'timeout', 'redirects': 1})
        self.assertEqual(requests, [self.URL, self.URL + '?hop=1'])


if __name__ == '__main__':
    unittest.main()

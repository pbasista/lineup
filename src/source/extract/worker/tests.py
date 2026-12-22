import runpy
import unittest
from pathlib import Path

from yt_dlp import YoutubeDL
from yt_dlp.extractor.youtube import YoutubeIE
from yt_dlp.utils import parse_qs, update_url_query


worker = runpy.run_path(str(Path(__file__).resolve().parents[2] / 'extract_prime.py'))


class Logger:
    def __init__(self):
        self.warnings = []

    def debug(self, message):
        pass

    def warning(self, message):
        self.warnings.append(message)


class WorkerOptimizations(unittest.TestCase):
    def test_ytcfg_preserves_match_precedence_and_parse_diagnostics(self):
        pages = (
            '<script>ytcfg.set({"VISITOR_DATA":"a ); not a terminator","client":{"version":1}});</script>'
            '<script>ytcfg.set({"VISITOR_DATA":"later"});</script>',
            'ytcfg.set\u2003(\n {"VISITOR_DATA":"spaces"}\n ) \t;',
            'ytcfg.set/* not a call */();\n ytcfg.set({"VISITOR_DATA":"after false marker"});',
            'ytcfg.set({\n"VISITOR_DATA":"multiline"});\n ytcfg.set({"VISITOR_DATA":"valid"});',
            'ytcfg.set({});\n ytcfg.set({"VISITOR_DATA":"after empty"});',
            'ytcfg.set({"VISITOR_DATA":"upstream matches the early }); in this string"});'
            'ytcfg.set({"VISITOR_DATA":"later"});',
            '<script>no configuration</script>',
        )
        logger = Logger()
        with YoutubeDL({'logger': logger, 'quiet': True}, auto_init=False) as ydl:
            baseline, optimized = YoutubeIE(ydl), YoutubeIE(ydl)
            optimized._search_regex = worker['fast_ytcfg_search'](optimized._search_regex)
            for page in pages:
                with self.subTest(page=page):
                    logger.warnings.clear()
                    baseline._printed_messages.clear()
                    expected = baseline.extract_ytcfg('abcdefghijk', page), list(logger.warnings)
                    logger.warnings.clear()
                    optimized._printed_messages.clear()
                    actual = optimized.extract_ytcfg('abcdefghijk', page), logger.warnings
                    self.assertEqual(actual, expected)

    def test_timedtext_translations_preserve_signed_query_fields(self):
        update = worker['caption_queries'](update_url_query)
        bases = (
            'https://www.youtube.com/api/timedtext?v=abcdefghijk&sig=A%2B%2Fa&lang=en&xosf=1'
            '&v=duplicate&empty=&escaped=a%26tlang%3Dfr#preview&tlang=fragment',
            '/api/timedtext?lang=fr&tlang=old&sig=B%2F%3D&fmt=srv3',
        )
        for url in bases:
            standard = {'fmt': 'vtt', 'xosf': []}
            pot = {'pot': 'token+/?&=', 'potc': '1', 'c': 'VISIONOS', **standard}
            for options in (
                {'tlang': 'de', **standard}, {'tlang': 'zh-Hant', **standard},
                standard, {'tlang': 'pt-BR', **standard},
                {'tlang': 'de', **pot}, {'tlang': 'es-419', **pot},
                {**pot, 'tlang': 'fr'}, {**pot, 'tlang': 'uk'},
                {'tlang': 'unusual +&é', **pot},
            ):
                with self.subTest(url=url, options=options):
                    self.assertEqual(update(url, options), update_url_query(url, options))
            unusual = {'tlang': 'es', 'pot': 'token/=', **standard}
            self.assertEqual(update(url, unusual, safe='/'), update_url_query(url, unusual, safe='/'))

    def test_repeated_media_queries_are_independent(self):
        parse = worker['media_queries'](parse_qs)
        url = ('https://r1.googlevideo.com/videoplayback?itag=140&blank=&xtags=sr%3D1%26acont%3Doriginal'
               '&n=a%2Bb&n=duplicate')
        expected = parse_qs(url)
        changed = parse(url)
        changed['n'].clear()
        changed['injected'] = ['value']
        self.assertEqual(parse(url), expected)
        self.assertEqual(parse(url, keep_blank_values=True), parse_qs(url, keep_blank_values=True))
        other = url.replace('a%2Bb', 'other')
        self.assertEqual(parse(other), parse_qs(other))
        self.assertEqual(parse(url), expected)


if __name__ == '__main__':
    unittest.main()

import { html, useState } from './vendor/preact-htm.module.js';
import { Details, Icon, PlaybackCache, playbackModeLabels, time } from './ui.js';
import {
  activeAudioOutput, androidDisplayFacts, androidPlaybackMetrics, androidRemoteHint, audioPath, benchmarkResultLabel, cecSetupHint,
  codecName, decoderIssueLabel, decodingLabel, displayHelp, displaySummary,
  frameRate, join, playbackDecoding, playbackVideo, playerStatus, recommendationEvidence, recommendationTitle, recommendedTrial,
  renderingLabel, trialFailureLabel, videoTier,
} from './capability.js';
import { locale, message, n, t } from './i18n.js';
import { sponsorLabel } from './sponsorblock.js';

const hasValue = (value) => value != null && value !== '' && (!Array.isArray(value) || value.length > 0);
const measure = (value, format) => Number.isFinite(value) ? format(value) : '';
const integer = new Intl.NumberFormat(locale, { maximumFractionDigits: 0 });
const decimal = new Intl.NumberFormat(locale, { minimumFractionDigits: 1, maximumFractionDigits: 1 });
const hundredths = new Intl.NumberFormat(locale, { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const compact = new Intl.NumberFormat(locale, { maximumFractionDigits: 2 });
const audioRate = new Intl.NumberFormat(locale);
const percentage = new Intl.NumberFormat(locale, { style: 'percent' });
const testDate = new Intl.DateTimeFormat(locale, { dateStyle: 'short', timeStyle: 'medium' });
const count = (value) => measure(value, (value) => integer.format(value));
const ms = (value, format = integer) => measure(value, (value) => t('{value} ms', { value: format.format(value) }));
const percent = (value) => measure(value, (value) => percentage.format(value));
const hz = (value) => value > 0 ? t('{value} Hz', { value: compact.format(value) }) : '';
const mhz = (value) => measure(value, (value) => t('{value} MHz', { value: integer.format(value) }));
const bits = (value) => value > 0 ? t('{value}-bit', { value: integer.format(value) }) : '';
const sampleShare = (events, samples) => samples > 0
  ? t('{events} of {samples} ({share})', { events: count(events), samples: count(samples), share: percent(events / samples) }) : '';
const checkTime = (seconds) => seconds > 0 ? new Date(seconds * 1000).toLocaleString(locale) : '';
const toolStatuses = { ready: t('Ready'), missing: t('Not installed yet'), error: t('Unavailable') };

function Facts({ rows }) {
  const available = rows.filter(([, value]) => hasValue(value));
  return available.length ? html`<${Details} rows=${available} />` : null;
}

function CodecTable({ codecs }) {
  return html`<div class="table-scroll"><table class="codec-evidence">
    <thead><tr><th scope="col">${t('Codec')}</th><th scope="col">${t('Hardware advertised by drivers')}</th><th scope="col">${t('Measured playback')}</th></tr></thead>
    <tbody>${codecs.map((codec) => html`<tr key=${codec.name}>
      <th scope="row">${codecName(codec.name)}</th>
      <td>${codec.advertised?.length ? codec.advertised.map((detail) => message(detail)).join('; ') : t('None detected')}</td>
      <td>${codec.status === 'verified' ? html`<strong>${t('Passed · {tier}', { tier: videoTier(codec.height, codec.fps) })}</strong><br />
        ${join(codec.profile, bits(codec.bit_depth), decodingLabel(codec.hardware ? codec.detail : null, codec.hardware))}`
        : codec.status === 'failed' ? html`<strong>${t('Did not pass')}</strong><br />${codec.detail && message(codec.detail)}` : t('Untested')}</td>
    </tr>`)}</tbody>
  </table></div>`;
}

const v4l2Recovered = (test) => test.retry_issue && !test.decoder_issue && test.hwdec === 'v4l2m2m-copy';

function Trial({ test }) {
  const passed = test.status === 'passed';
  const format = test.name
    ? join(codecName(test.name), videoTier(test.height, test.fps), test.profile, bits(test.bit_depth))
    : message(test.label);
  const decoding = test.name && (passed || test.hwdec || test.decoder) ? decodingLabel(test.hwdec, test.hardware) : '';
  const rendering = renderingLabel(test.render_path);
  const avsync = ms(test.avsync_p95_ms, compact);
  const path = test.name ? join(decoding, rendering) : audioPath(test.audio, test.audio_device);
  const measurements = join(Number.isFinite(test.dropped) && n('{count} dropped frame after startup', '{count} dropped frames after startup', test.dropped),
    avsync && t('A/V offset (p95): {time}', { time: avsync }));
  const issue = decoderIssueLabel(test.decoder_issue);
  const retry = decoderIssueLabel(test.retry_issue);
  const status = join(!passed && trialFailureLabel(test.failure_kind), issue,
    test.software_after_init && t('V4L2 not attempted after an earlier initialization failure'),
    v4l2Recovered(test) ? t('V4L2 recovered on retry') : retry && t('V4L2 retried'));
  return html`<li><details class="trial">
    <summary>
      <span class=${`tag ${passed ? 'tag-accent' : 'tag-warn'}`}>${passed ? t('Passed') : t('Failed')}</span> ${format}
      ${status && html`<span class="test-summary-line">${status}</span>`}
      ${(path || measurements) && html`<span class="test-summary-line muted">${join(path, measurements)}</span>`}
    </summary>
    ${test.reason && html`<p>${message(test.reason)}</p>`}
    <${Facts} rows=${[
      [t('Retry reason'), retry], [t('First attempt detail'), test.retry_detail && message(test.retry_detail)],
      [t('Decoder issue detail'), test.decoder_detail && message(test.decoder_detail)],
      [t('Video size'), test.width > 0 && test.height > 0 ? `${test.width} × ${test.height}` : ''],
      [t('Video decoding'), decoding], [t('Video decoder'), test.decoder], [t('Decoder interop'), test.hwdec_interop],
      [t('Copy-back'), test.copy_back], [t('Rendering path'), rendering], [t('Renderer'), test.renderer && message(test.renderer)],
      [t('Video output / context'), join(test.vo, test.gpu_context)], [t('Display refresh'), hz(test.display_refresh)],
      [t('Audio output'), audioPath(test.audio, test.audio_device)], [t('Dropped frames after startup'), count(test.dropped)],
      [t('A/V offset (95th percentile)'), avsync], [t('Playback speed'), measure(test.realtime_ratio, (value) => t('{value}× real time', { value: hundredths.format(value) }))],
      [t('Player CPU share'), percent(test.cpu_share)], [t('System CPU busy'), percent(test.system_busy_share)],
      [t('Measured duration'), measure(test.wall_seconds, (value) => t('{value} s', { value: decimal.format(value) }))],
    ]} />
  </details></li>`;
}

function TrialList({ tests }) {
  return html`<ul class="test-trials" role="list">${tests.map((test) => html`<${Trial} key=${test.label} test=${test} />`)}</ul>`;
}

function testTotals(tests) {
  let passed = 0;
  for (const test of tests) if (test.status === 'passed') passed++;
  return { passed: count(passed), total: count(tests.length) };
}

function TestRun({ entry, latest, fullTests }) {
  const [open, setOpen] = useState(false);
  const issue = entry.tests.find((test) => test.decoder_issue)?.decoder_issue;
  const decoder = decoderIssueLabel(issue) || (entry.tests.some(v4l2Recovered) ? t('V4L2 recovered on retry')
    : entry.tests.some((test) => test.retry_issue) ? t('V4L2 retried') : '');
  const date = new Date(entry.timestamp * 1000);
  return html`<li><details class="test-run" onToggle=${(event) => setOpen(event.currentTarget.open)}>
    <summary>
      ${latest && html`<strong>${t('Latest recorded run')}</strong> `}
      <time dateTime=${date.toISOString()}>${testDate.format(date)}</time>
      <span class="test-summary-line">${join(entry.quick ? t('Quick test') : t('Full test'), benchmarkResultLabel(entry),
        t('{passed} of {total} passed', testTotals(entry.tests)))}</span>
      ${(entry.retained || decoder) && html`<span class="test-summary-line">${join(entry.retained && t('Earlier hardware recommendation kept'), decoder)}</span>`}
    </summary>
    ${open && html`<${TrialList} tests=${fullTests || entry.tests} />`}
  </details></li>`;
}

function TestHistory({ history, running, latestTests }) {
  const tests = history[0].tests;
  const help = running ? ''
    : tests.some((test) => test.decoder_issue === 'unavailable')
      ? t('Check that the LineUp device has a compatible V4L2 decoder, then test again.')
      : tests.some((test) => test.decoder_issue === 'release')
        ? t('Wait for playback to stop completely, then test again.')
        : tests.some((test) => test.decoder_issue)
          ? t('Run the playback test again to check whether V4L2 starts reliably.') : '';
  return html`<section class="settings-block" aria-labelledby="test-history-title">
    <h3 id="test-history-title">${t('Playback test history')}</h3>
    ${help && html`<p class="test-error">${help}</p>`}
    <ol class="test-history" role="list">
      ${history.map((entry, index) => html`<${TestRun} key=${entry.timestamp} entry=${entry} latest=${index === 0}
        fullTests=${index === 0 && latestTests} />`)}
    </ol>
  </section>`;
}

function androidPlaybackFacts(player) {
  const video = playbackVideo(player) || Boolean(player.video);
  return [
    ...(video ? [
      [t('Selected video'), player.video],
      [t('Video size'), player.width > 0 && player.height > 0 ? `${player.width} × ${player.height}` : t('Not reported')],
      [t('Source frame rate'), frameRate(player.fps) || t('Not reported')],
      [t('Stream dynamic range'), typeof player.hdr === 'boolean' ? player.hdr ? t('HDR') : t('SDR') : t('Not reported')],
      [t('Display rendering'), player.tunnel ? t('Tunneled') : ''],
    ] : []),
    [t('Audio track'), player.audio],
    ...androidPlaybackMetrics(player),
  ];
}

function CurrentPlayback({ player, cache, active, message: statusMessage, segments, presentation, android, youtubeLive }) {
  const video = !android && playbackVideo(player);
  const decoding = !android && playbackDecoding(player, video);
  const buffer = join(measure(player.buffer_percent, (value) => percentage.format(value / 100)),
    measure(player.buffer_seconds, (value) => t('{value} s buffered', { value: decimal.format(value) })));
  const note = /^(Video playback is overloaded|Video output failed|No compatible video format)/.test(statusMessage) ? message(statusMessage) : '';
  const still = !youtubeLive && player.live_still;
  const detail = still ? t('The camera resolution is too high for live video on this device.')
    : player.status === 'error' ? (statusMessage ? message(statusMessage) : t('Press Play to retry.'))
    : presentation?.audio_sink ? ''
    : !active ? t('Start playback to see the active decoder and outputs.')
    : (android ? player.video || player.audio : decoding) ? '' : t('Waiting for the player to report the selected tracks.');
  return html`<section class="settings-block stack"><h3>${t('Current playback')}</h3>
    ${detail && html`<p class="muted">${detail}</p>`}
    <${Facts} rows=${[
      [t('Status'), still ? player.status === 'paused' ? t('Snapshots paused') : t('Snapshots (not live)') : playerStatus(player.status)],
      [t('Active audio output'), presentation?.audio_sink || (!android && active ? join(activeAudioOutput(player), player.audio_sink && player.audio) : '')],
      ...(active && !still ? [
        ...(android ? androidPlaybackFacts(player) : [
          [t('Video decoding'), decoding], [t('Selected video'), video ? join(codecName(player.codec), player.profile, frameRate(player.fps)) : ''],
          [t('Video size'), video && player.height > 0 ? (player.width > 0 ? `${player.width} × ${player.height}` : `${player.height}p`) : ''],
          [t('Video decoder'), video && player.decoder !== 'unknown' ? player.decoder : ''], [t('Pixel format'), video ? player.pixel_format : ''],
          [t('Decoder interop'), video ? player.hwdec_interop : ''], [t('Copy-back'), video ? player.copy_back : null],
          [t('Display rendering'), renderingLabel(player.render_path)], [t('Active renderer'), player.render_path === 'none' ? '' : player.renderer && message(player.renderer)],
          [t('Video output / context'), player.render_path === 'none' ? '' : join(player.vo, player.gpu_context)],
          [t('Audio track'), join(codecName(player.audio_codec), player.audio_channels && n('{count} channel', '{count} channels', player.audio_channels))],
          [t('Output format'), join(player.output_channels, player.output_rate && t('{value} kHz', { value: audioRate.format(player.output_rate / 1000) }))],
          [t('Dropped frames'), video ? count(player.dropped) : ''], [t('Decoder drops'), video ? count(player.decoder_dropped) : ''],
          [t('A/V offset'), video && Number.isFinite(player.avsync) ? ms(player.avsync * 1000) : ''],
        ]),
        [t('Buffer'), buffer || (player.status === 'buffering' ? t('Buffering') : '')],
        [t('Playback adjustment'), note],
        [t('Replay cache'), youtubeLive ? null : player.cache_status, () => html`<${PlaybackCache} ...${{ player, cache }} />`],
        [t('Audio scene preview'), player.preview && message(player.preview)],
      ] : []),
    ]} />
    ${active && !youtubeLive && segments.length > 0 && html`<details><summary>${n('{count} SponsorBlock segment', '{count} SponsorBlock segments', segments.length)}</summary><ul>${segments.map(({ start, end, category }) => html`<li key=${`${start}:${end}:${category}`}>${time(start)}–${time(end)} · ${sponsorLabel(category)}</li>`)}</ul></details>`}
  </section>`;
}

function CpuPower({ cpu }) {
  const { measured_mhz, reported_mhz, max_mhz, temperature_c, undervoltage, reduced, recent } = cpu;
  const lowVoltage = undervoltage === true;
  const voltageStatus = lowVoltage ? t('Undervoltage detected')
    : undervoltage === false ? t('No undervoltage detected') : t('Voltage status unavailable');
  return html`<section class="settings-block cpu-power" aria-labelledby="cpu-power-title">
    <div class="cpu-power-head">
      <h3 id="cpu-power-title">${t('CPU & power')}</h3>
      <span class=${lowVoltage ? 'tag tag-warn' : 'tag'}>${lowVoltage && html`<${Icon} name="alert" />`}${voltageStatus}</span>
    </div>
    ${lowVoltage && html`<p class="cpu-power-warning">${t('Check the power supply and cable.')}</p>`}
    <${Facts} rows=${[
      [t('Measured clock (estimate)'), mhz(measured_mhz) || t('Unavailable')],
      [t('OS-reported clock'), mhz(reported_mhz) || t('Unavailable')],
      [t('CPU temperature'), measure(temperature_c, (value) => t('{value} °C', { value: decimal.format(value) })) || t('Unavailable')],
      [t('Hardware max clock'), mhz(max_mhz)],
    ]} />
    ${reduced === true && html`<p class="cpu-power-warning">${t('The measured clock is well below the OS reading. This does not identify the cause.')}</p>`}
    ${recent?.samples > 0 && html`<div class="cpu-history">
      <h4 class="eyebrow">${n('Last {count} sample', 'Last {count} samples', recent.samples)}</h4>
      <${Facts} rows=${[
        [t('Clock well below reported'), sampleShare(recent.reduced, recent.measured) || t('No clock comparisons')],
        [t('Undervoltage'), sampleShare(recent.undervoltage, recent.voltage) || t('No voltage readings')],
      ]} />
    </div>`}
  </section>`;
}

function Recommendation({ device, latestTest, settings, connected, running, testError, run }) {
  const android = device.android === true;
  const trial = !android && (recommendedTrial(device) || device.tests?.find((test) => test.name && test.vo));
  const paths = trial && join(codecName(trial.name), decodingLabel(trial.hwdec, trial.hardware), renderingLabel(trial.render_path));
  const retained = device.benchmark_retained;
  const evidence = running ? t('Testing…') : testError ? t('Latest test incomplete')
    : retained ? t('Earlier hardware recommendation kept') : recommendationEvidence(device);
  const override = join(settings.mode !== 'auto' && playbackModeLabels[settings.mode],
    settings.max_height > 0 && t('{height}p limit', { height: settings.max_height }), !android && settings.hwdec === false && t('Hardware decoding off'));
  const advertised = !android && device.codecs?.filter((codec) => codec.advertised?.length).map((codec) => codecName(codec.name)).join(', ');
  const setup = !android && (device.mpv_available === false ? t('Install mpv')
    : device.audio?.length === 0 && settings.audio_device === 'auto' ? t('No audio output detected') : '');
  const canVerifyVideo = !android && device.display === true && !setup && !running && !testError;
  const nextStep = canVerifyVideo && !device.tested && !device.tests?.length ? t('Run the playback tests to check which video quality works on this device.')
    : canVerifyVideo && device.recommended === 'audio' && device.tests?.length ? t('If you expected video, check the outputs and test again.') : '';
  return html`<section class="settings-block recommendation stack" aria-labelledby="recommendation-title">
    <div class="recommendation-top">
      <span class="panel-icon"><${Icon} name=${device.recommended === 'audio' ? 'speaker' : 'screen'} /></span>
      <div>
        <p class="eyebrow" id="recommendation-title">${setup ? t('Playback setup') : t('Device recommendation')}</p>
        <div class="recommendation-title"><h3>${setup || recommendationTitle(device)}</h3>${!setup && evidence && html`<span class=${`tag ${testError && !running ? 'tag-warn' : ''}`}>${evidence}</span>`}</div>
      </div>
    </div>
    ${nextStep && html`<p>${nextStep}</p>`}
    ${retained && latestTest && html`<p class="test-error">${t('Latest recorded result: {result}. Auto mode keeps the earlier hardware recommendation because V4L2 did not initialize reliably.',
      { result: benchmarkResultLabel(latestTest) })}</p>`}
    ${!setup && html`<div class="stack">
      <p class="muted">${override ? t('Current settings: {settings}. Using the recommendation resets these choices.', { settings: override })
        : t('Auto mode follows the device recommendation.')}</p>
      <div class="actions">
        <button type="button" disabled=${!connected || !device.recommended || !override} onClick=${() => run('settings', {
          patch: android ? { mode: 'auto', max_height: 0 } : { mode: 'auto', max_height: 0, hwdec: true },
        }, { success: t('Using the device recommendation.') })}><${Icon} name="check" />${t('Use recommended')}</button>
        <button type="button" disabled=${!connected || settings.mode === 'audio'} onClick=${() => run('settings', { patch: { mode: 'audio' } }, { success: t('Audio-only mode selected.') })}><${Icon} name="speaker" />${t('Use audio only')}</button>
      </div>
    </div>`}
    ${(device.reason || paths || advertised) && html`<details><summary>${t('Recommendation details')}</summary>
      ${device.reason && html`<p>${message(device.reason)}</p>`}
      <${Facts} rows=${[[retained ? t('Retained video path') : t('Video path tested'), paths], [t('Hardware decoding advertised'), advertised]]} />
    </details>`}
  </section>`;
}

function AndroidDisplay({ device, player, baseUrl, captureTV, screenAvailable }) {
  return html`<section class="settings-block stack">
    <h3>${t('Android TV')}</h3>
    <${Facts} rows=${[
      [t('Device'), join(device.model, device.arch)], [t('Android version'), device.android_version],
      ...androidDisplayFacts(device, player),
      [t('Display HDR formats'), device.hdr?.length ? device.hdr : t('None reported')],
      [t('Hardware video codecs'), device.codecs?.length ? device.codecs : t('None reported')],
      [t('Codecs with tunneled playback'), device.tunneled?.map((codec) => codecName(codec === 'avc' ? 'h264' : codec))],
      [t('Controller address'), baseUrl],
    ]} />
    <div><button type="button" disabled=${!screenAvailable} onClick=${captureTV}><${Icon} name="screen" />${t('Capture screen')}</button></div>
  </section>`;
}

export default function Diagnostics({ snapshot, run, captureTV, screenAvailable, connected, youtubeLive }) {
  const {
    cpu, device = {}, player = {}, cache, settings = {}, tools = {}, remote, base_url, message: statusMessage = '', segments = [],
    presentation, tv, playback_active, benchmark_running, benchmark_error, benchmark_history: history = [],
  } = snapshot;
  const [pending, setPending] = useState(null);
  const android = device.android === true;
  const running = !android && (benchmark_running || pending === 'benchmark');
  const audioOnlyTest = device.display === false;
  const busy = playback_active || presentation?.active;
  const missingPlayer = device.mpv_available === false;
  const tests = device.tests ?? [];
  let testSummary;
  if (tests.length && (!history.length || device.benchmark_retained)) {
    const totals = testTotals(tests);
    testSummary = device.benchmark_retained ? t('Tests behind retained recommendation ({passed} of {total} passed)', totals)
      : running ? t('Previous playback tests ({passed} of {total} passed)', totals)
      : t('Recorded playback tests ({passed} of {total} passed)', totals);
  }
  async function test(op) {
    setPending(op);
    try { await run(op); } finally { setPending(null); }
  }
  const sinks = device.audio_devices?.length ? device.audio_devices.map((sink) => join(sink.name, sink.status && message(sink.status))) : device.audio;
  const testNote = !connected ? t('Connect to LineUp to check or test the outputs.')
    : running ? t('Testing with muted sample media. Starting playback ends the test.')
    : missingPlayer ? t('Install mpv on the LineUp device, or correct its configured mpv path. Then check outputs again.')
    : busy ? (playback_active && presentation?.active ? t('Stop playback and the slideshow before testing.')
      : presentation?.active ? t('Stop the slideshow before testing.') : t('Stop playback before testing.'))
    : device.display == null ? t('Check outputs first so LineUp can detect the display and audio.')
    : audioOnlyTest ? t('The audio test opens an output without playing audible sound.')
    : t('Tests use muted samples and may show full-screen video.');
  const displayNote = audioOnlyTest ? (tv?.power === 'standby' ? t('Wake the TV before testing video.') : displayHelp(device)) : '';
  const cecMissing = device.cec === 'No CEC adapter' || device.cec === 'Disabled by --no-cec';
  const toolStatus = toolStatuses[tools.status] ?? t('Waiting for status');
  return html`<div class="view-stack">
    <header class="view-heading"><div><p class="eyebrow">${t('Device diagnostics')}</p><h2>${t('Hardware')}</h2><p>${android
      ? t('Inspect the display, playback, and TV remote.')
      : t('Inspect device health and playback, test outputs, and check the TV remote.')}</p></div><span class="view-icon"><${Icon} name="chip" /></span></header>
    <div class="settings-layout">
    <div class="settings-stack">
    <${Recommendation} ...${{ device, settings, connected, running, run }} testError=${!android && benchmark_error} latestTest=${history[0]} />
    ${!android && html`<section class="settings-block stack">
      <h3>${t('Outputs & tests')}</h3>
      <div class="actions">
        <button type="button" disabled=${!connected || Boolean(pending) || running} onClick=${() => test('probe')}><${Icon} name="refresh" />${pending === 'probe' ? t('Checking…') : t('Check outputs')}</button>
        <button type="button" disabled=${!connected || Boolean(pending) || (!running && (busy || missingPlayer || device.display == null))}
          aria-describedby="device-test-note" onClick=${() => test(running ? 'cancel_benchmark' : 'benchmark')}><${Icon} name=${running ? 'stop' : audioOnlyTest ? 'speaker' : 'play'} />${running ? t('Cancel test') : audioOnlyTest ? t('Test audio') : t('Test playback')}</button>
        <button type="button" disabled=${!screenAvailable || running} onClick=${captureTV}><${Icon} name="screen" />${t('Capture screen')}</button>
      </div>
      <p class="muted" id="device-test-note" role="status">${testNote}${connected && !missingPlayer && settings.audio_device && settings.audio_device !== 'auto'
        ? ` ${t('Tests choose an audio output automatically, regardless of your saved choice.')}` : ''}</p>
      ${benchmark_error && !running && !missingPlayer && html`<p role="status" class="test-error">${t('Could not finish the test: {error}', { error: message(benchmark_error) })}</p>`}
      <${Facts} rows=${[
        [t('Device'), join(device.model, device.arch)], [t('Display'), displaySummary(device)],
        [t('Display check'), device.display_status !== 'missing' && device.display_status && message(device.display_status)], [t('Refresh rate'), hz(device.display_refresh)],
        [t('Audio outputs'), sinks?.length ? sinks : device.audio ? t('No accessible output detected') : t('Waiting for output check')],
        [device.benchmark_retained ? t('Retained audio output') : t('Tested audio output'), device.tested ? audioPath(device.audio_active, device.audio_device) : ''],
      ]} />
      ${displayNote && html`<p class="muted">${displayNote}</p>`}
      ${device.audio?.length === 0 && html`<p class="muted">${t('No accessible audio output was found. Connect speakers or headphones to the LineUp device, or check its sound settings, then check outputs again.')}</p>`}
    </section>
    ${history.length > 0 && html`<${TestHistory} history=${history} running=${running}
      latestTests=${!device.benchmark_retained && tests.length > 0 && tests} />`}`}
    <${CurrentPlayback} ...${{ player, cache, segments, presentation, android, youtubeLive }} message=${statusMessage} active=${playback_active} />
    ${!android && cpu && html`<${CpuPower} cpu=${cpu} />`}
    </div>
    <div class="settings-stack">
    ${android ? html`<${AndroidDisplay} ...${{ device, player, captureTV, screenAvailable }} baseUrl=${base_url} />`
      : html`<section class="settings-block stack"><h3>${t('Rendering & video decoders')}</h3>
      <p class="muted">${t('Rendering puts frames on the display. Decoding can use the CPU even when rendering uses the GPU.')}</p>
      ${device.benchmark_retained && html`<p class="muted">${t('The rendering and codec results shown here come from the earlier test used for the recommendation.')}</p>`}
      ${device.render_path ? html`<${Facts} rows=${[
        [t('Tested rendering path'), renderingLabel(device.render_path)], [t('Tested renderer'), device.renderer && message(device.renderer)],
        [t('Tested graphics context'), device.gpu_context],
      ]} />` : html`<p class="muted">${audioOnlyTest ? t('No usable display to test rendering.') : t('No video rendering path has passed the tests yet.')}</p>`}
      ${device.codecs?.length > 0 && html`<${CodecTable} codecs=${device.codecs} />`}
      ${testSummary ? html`<details class="test-results"><summary>${testSummary}</summary>
        <${TrialList} tests=${tests} /></details>`
        : !history.length && !running && html`<p class="muted">${t('No playback test results yet.')}</p>`}
    </section>`}
    <section class="settings-block stack">
      <div><h3>${t('TV remote input')}</h3>
        <p class="muted">${android ? androidRemoteHint() : cecSetupHint(device.cec)}</p>
      </div>
      <${Facts} rows=${[
        [t('Last TV remote key'), remote || t('None received')],
        ...(!android ? [['HDMI-CEC', device.cec ? message(device.cec) : t('Not checked yet')]] : []),
      ]} />
      ${!android && device.cec && !cecMissing && html`<p class="muted">${t('When playback is idle, try a direction key to check reception. The key still performs its assigned action.')}</p>`}
    </section>
    ${!android && html`<section class="settings-block stack"><h3>${t('YouTube tools')}</h3>
      ${tools.status === 'missing' && html`<p class="muted">${t('LineUp normally installs these automatically. If this persists, check the device’s internet connection and that tool updates are enabled.')}</p>`}
      ${tools.status === 'error' && html`<p class="muted">${t('New YouTube links cannot play until these tools are ready. Check the error below and the device’s internet connection.')}</p>`}
      <${Facts} rows=${[[t('Status'), toolStatus], [t('Version'), tools.version], [t('Last check'), checkTime(tools.last_check)], [t('Next retry'), checkTime(tools.next_retry)], [t('Last error'), tools.error && message(tools.error)], [t('Rollback'), tools.rollback_reason && message(tools.rollback_reason)], [t('Controller address'), base_url]]} />
    </section>`}
    </div>
    </div>
  </div>`;
}

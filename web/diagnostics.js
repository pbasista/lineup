import { html, useState } from './vendor/preact-htm.module.js';
import { Details, Icon, PlaybackCache, playbackModeLabels, time } from './ui.js';
import {
  audioPath, cecSetupHint, codecName, decodingLabel, displayHelp, displaySummary, frameRate, join,
  playbackDecoding, playbackVideo, playerStatus, recommendationEvidence, recommendationTitle, recommendedTrial,
  renderingLabel, videoTier,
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
const count = (value) => measure(value, (value) => integer.format(value));
const ms = (value) => measure(value, (value) => t('{value} ms', { value: integer.format(value) }));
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

function Trial({ test }) {
  const passed = test.status === 'passed';
  const format = test.name
    ? join(codecName(test.name), videoTier(test.height, test.fps), test.profile, bits(test.bit_depth))
    : message(test.label);
  const decoding = test.name && (passed || test.hwdec || test.decoder) ? decodingLabel(test.hwdec, test.hardware) : '';
  return html`<li><details class="trial">
    <summary><span class=${`tag ${passed ? 'tag-accent' : 'tag-warn'}`}>${passed ? t('Passed') : t('Failed')}</span> ${format}</summary>
    ${test.reason && html`<p>${message(test.reason)}</p>`}
    <${Facts} rows=${[
      [t('Video size'), test.width > 0 && test.height > 0 ? `${test.width} × ${test.height}` : ''],
      [t('Video decoding'), decoding], [t('Video decoder'), test.decoder], [t('Decoder interop'), test.hwdec_interop],
      [t('Copy-back'), test.copy_back], [t('Rendering path'), renderingLabel(test.render_path)], [t('Renderer'), test.renderer && message(test.renderer)],
      [t('Video output / context'), join(test.vo, test.gpu_context)], [t('Display refresh'), hz(test.display_refresh)],
      [t('Audio output'), audioPath(test.audio, test.audio_device)], [t('Dropped frames after startup'), count(test.dropped)],
      [t('A/V offset (95th percentile)'), ms(test.avsync_p95_ms)], [t('Playback speed'), measure(test.realtime_ratio, (value) => t('{value}× real time', { value: hundredths.format(value) }))],
      [t('Player CPU share'), percent(test.cpu_share)], [t('System CPU busy'), percent(test.system_busy_share)],
      [t('Measured duration'), measure(test.wall_seconds, (value) => t('{value} s', { value: decimal.format(value) }))],
    ]} />
  </details></li>`;
}

function CurrentPlayback({ player, cache, active, message: statusMessage, segments }) {
  const video = playbackVideo(player);
  const decoding = playbackDecoding(player, video);
  const buffer = join(measure(player.buffer_percent, (value) => percentage.format(value / 100)),
    measure(player.buffer_seconds, (value) => t('{value} s buffered', { value: decimal.format(value) })));
  const note = /^(Video playback is overloaded|Video output failed|No compatible video format)/.test(statusMessage) ? message(statusMessage) : '';
  const still = player.live_still;
  const detail = still ? t('The camera resolution is too high for live video on this device.')
    : player.status === 'error' ? (statusMessage ? message(statusMessage) : t('Press Play to retry.'))
    : !active ? t('Start playback to see the active decoder and outputs.')
    : decoding ? '' : t('Waiting for the player to report the selected tracks.');
  return html`<section class="settings-block stack"><h3>${t('Current playback')}</h3>
    ${detail && html`<p class="muted">${detail}</p>`}
    <${Facts} rows=${[
      [t('Status'), still ? player.status === 'paused' ? t('Snapshots paused') : t('Snapshots (not live)') : playerStatus(player.status)],
      ...(active && !still ? [
        [t('Video decoding'), decoding], [t('Selected video'), video ? join(codecName(player.codec), player.profile, frameRate(player.fps)) : ''],
        [t('Video size'), video && player.height > 0 ? (player.width > 0 ? `${player.width} × ${player.height}` : `${player.height}p`) : ''],
        [t('Video decoder'), video && player.decoder !== 'unknown' ? player.decoder : ''], [t('Pixel format'), video ? player.pixel_format : ''],
        [t('Decoder interop'), video ? player.hwdec_interop : ''], [t('Copy-back'), video ? player.copy_back : null],
        [t('Display rendering'), renderingLabel(player.render_path)], [t('Active renderer'), player.render_path === 'none' ? '' : player.renderer && message(player.renderer)],
        [t('Video output / context'), player.render_path === 'none' ? '' : join(player.vo, player.gpu_context)],
        [t('Audio track'), join(codecName(player.audio_codec), player.audio_channels && n('{count} channel', '{count} channels', player.audio_channels))],
        [t('Active audio output'), join(player.audio_sink, audioPath(player.audio, player.audio_device))],
        [t('Output format'), join(player.output_channels, player.output_rate && t('{value} kHz', { value: audioRate.format(player.output_rate / 1000) }))],
        [t('Dropped frames'), video ? count(player.dropped) : ''], [t('Decoder drops'), video ? count(player.decoder_dropped) : ''],
        [t('A/V offset'), video && Number.isFinite(player.avsync) ? ms(player.avsync * 1000) : ''],
        [t('Buffer'), buffer || (player.status === 'buffering' ? t('Buffering') : '')],
        [t('Playback adjustment'), note], [t('Replay cache'), player.cache_status, () => html`<${PlaybackCache} ...${{ player, cache }} />`],
        [t('Audio scene preview'), player.preview && message(player.preview)],
      ] : []),
    ]} />
    ${active && segments.length > 0 && html`<details><summary>${n('{count} SponsorBlock segment', '{count} SponsorBlock segments', segments.length)}</summary><ul>${segments.map(({ start, end, category }) => html`<li key=${`${start}:${end}:${category}`}>${time(start)}–${time(end)} · ${sponsorLabel(category)}</li>`)}</ul></details>`}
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

function Recommendation({ device, settings, connected, running, testError, run }) {
  const trial = recommendedTrial(device) || device.tests?.find((test) => test.name && test.vo);
  const paths = trial && join(codecName(trial.name), decodingLabel(trial.hwdec, trial.hardware), renderingLabel(trial.render_path));
  const evidence = running ? t('Testing…') : testError ? t('Latest test incomplete') : recommendationEvidence(device);
  const override = join(settings.mode !== 'auto' && playbackModeLabels[settings.mode],
    settings.max_height > 0 && t('{height}p limit', { height: settings.max_height }), settings.hwdec === false && t('Hardware decoding off'));
  const advertised = device.codecs?.filter((codec) => codec.advertised?.length).map((codec) => codecName(codec.name)).join(', ');
  const setup = device.mpv_available === false ? t('Install mpv')
    : device.audio?.length === 0 && settings.audio_device === 'auto' ? t('No audio output detected') : '';
  const canVerifyVideo = device.display === true && !setup && !running && !testError;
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
    ${!setup && html`<div class="stack">
      <p class="muted">${override ? t('Current settings: {settings}. Using the recommendation resets these choices.', { settings: override })
        : t('Auto mode follows the device recommendation.')}</p>
      <div class="actions">
        <button type="button" disabled=${!connected || !device.recommended || !override} onClick=${() => run('settings', { patch: { mode: 'auto', max_height: 0, hwdec: true } }, { success: t('Using the device recommendation.') })}><${Icon} name="check" />${t('Use recommended')}</button>
        <button type="button" disabled=${!connected || settings.mode === 'audio'} onClick=${() => run('settings', { patch: { mode: 'audio' } }, { success: t('Audio-only mode selected.') })}><${Icon} name="speaker" />${t('Use audio only')}</button>
      </div>
    </div>`}
    ${(device.reason || paths || advertised) && html`<details><summary>${t('Recommendation details')}</summary>
      ${device.reason && html`<p>${message(device.reason)}</p>`}
      <${Facts} rows=${[[t('Video path tested'), paths], [t('Hardware decoding advertised'), advertised]]} />
    </details>`}
  </section>`;
}

export default function Diagnostics({ snapshot, run, captureTV, screenAvailable, connected }) {
  const {
    cpu, device = {}, player = {}, cache, settings = {}, tools = {}, remote, base_url, message: statusMessage = '', segments = [],
    presentation, tv, playback_active, benchmark_running, benchmark_error,
  } = snapshot;
  const [pending, setPending] = useState(null);
  const running = benchmark_running || pending === 'benchmark';
  const audioOnlyTest = device.display === false;
  const busy = playback_active || presentation?.active;
  const missingPlayer = device.mpv_available === false;
  const tests = device.tests ?? [];
  let testSummary;
  if (tests.length) {
    let passed = 0;
    for (const test of tests) if (test.status === 'passed') passed++;
    const totals = { passed: count(passed), total: count(tests.length) };
    testSummary = running ? t('Previous playback tests ({passed} of {total} passed)', totals)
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
    <header class="view-heading"><div><p class="eyebrow">${t('Device diagnostics')}</p><h2>${t('Hardware')}</h2><p>${t('Inspect device health and playback, test outputs, and check the TV remote.')}</p></div><span class="view-icon"><${Icon} name="chip" /></span></header>
    <div class="settings-layout">
    <div class="settings-stack">
    <${Recommendation} ...${{ device, settings, connected, running, run }} testError=${benchmark_error} />
    <section class="settings-block stack">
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
        [t('Tested audio output'), device.tested ? audioPath(device.audio_active, device.audio_device) : ''],
      ]} />
      ${displayNote && html`<p class="muted">${displayNote}</p>`}
      ${device.audio?.length === 0 && html`<p class="muted">${t('No accessible audio output was found. Connect speakers or headphones to the LineUp device, or check its sound settings, then check outputs again.')}</p>`}
    </section>
    <${CurrentPlayback} ...${{ player, cache, segments }} message=${statusMessage} active=${playback_active} />
    ${cpu && html`<${CpuPower} cpu=${cpu} />`}
    </div>
    <div class="settings-stack">
    <section class="settings-block stack"><h3>${t('Rendering & video decoders')}</h3>
      <p class="muted">${t('Rendering puts frames on the display. Decoding can use the CPU even when rendering uses the GPU.')}</p>
      ${device.render_path ? html`<${Facts} rows=${[
        [t('Tested rendering path'), renderingLabel(device.render_path)], [t('Tested renderer'), device.renderer && message(device.renderer)],
        [t('Tested graphics context'), device.gpu_context],
      ]} />` : html`<p class="muted">${audioOnlyTest ? t('No usable display to test rendering.') : t('No video rendering path has passed the tests yet.')}</p>`}
      ${device.codecs?.length > 0 && html`<${CodecTable} codecs=${device.codecs} />`}
      ${tests.length ? html`<details class="test-results"><summary>${testSummary}</summary>
        <ul>${tests.map((test) => html`<${Trial} key=${test.label} test=${test} />`)}</ul></details>`
        : !running && html`<p class="muted">${t('No playback test results yet.')}</p>`}
    </section>
    <section class="settings-block stack">
      <div><h3>${t('TV remote input')}</h3>
        <p class="muted">${cecSetupHint(device.cec)}</p>
      </div>
      <${Facts} rows=${[[t('Last TV remote key'), remote || t('None received')], ['HDMI-CEC', device.cec ? message(device.cec) : t('Not checked yet')]]} />
      ${device.cec && !cecMissing && html`<p class="muted">${t('When playback is idle, try a direction key to check reception. The key still performs its assigned action.')}</p>`}
    </section>
    <section class="settings-block stack"><h3>${t('YouTube tools')}</h3>
      ${tools.status === 'missing' && html`<p class="muted">${t('LineUp normally installs these automatically. If this persists, check the device’s internet connection and that tool updates are enabled.')}</p>`}
      ${tools.status === 'error' && html`<p class="muted">${t('New YouTube links cannot play until these tools are ready. Check the error below and the device’s internet connection.')}</p>`}
      <${Facts} rows=${[[t('Status'), toolStatus], [t('Version'), tools.version], [t('Last check'), checkTime(tools.last_check)], [t('Next retry'), checkTime(tools.next_retry)], [t('Last error'), tools.error && message(tools.error)], [t('Rollback'), tools.rollback_reason && message(tools.rollback_reason)], [t('Controller address'), base_url]]} />
    </section>
    </div>
    </div>
  </div>`;
}

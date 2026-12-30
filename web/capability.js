import { locale, message, t } from './i18n.js';

const codecNames = { h264: 'H.264', hevc: 'HEVC', av1: 'AV1', vp8: 'VP8', vp9: 'VP9', mpeg2video: 'MPEG-2', mpeg4: 'MPEG-4', aac: 'AAC', opus: 'Opus', vorbis: 'Vorbis' };
const outputNames = { drm: t('Direct display'), wayland: t('Wayland desktop'), x11: t('X11 desktop') };
const playerLabels = { idle: t('Ready'), loading: t('Loading'), playing: t('Playing'), paused: t('Paused'), buffering: t('Buffering'), error: t('Playback error') };
const fpsFormat = new Intl.NumberFormat(locale, { maximumFractionDigits: 2 });
const dimension = new Intl.NumberFormat(locale, { useGrouping: false });
const integer = new Intl.NumberFormat(locale, { maximumFractionDigits: 0 });
const androidCounters = [
  ['rendered', t('Rendered frames')], ['dropped', t('Dropped frames')], ['skipped', t('Skipped frames')],
  ['stalls', t('Stalls')], ['underruns', t('Player underruns')], ['nativeUnderruns', t('Android underruns')],
  ['transitions', t('Playback transitions')],
];

export const join = (...parts) => parts.filter(Boolean).join(' · ');
export const codecName = (name) => name ? codecNames[name] ?? name : '';
export const playerStatus = (status) => playerLabels[status] ?? '';
export const hasPlayback = (status) => status === 'loading' || status === 'playing' || status === 'paused' || status === 'buffering';
export const frameRate = (fps) => fps > 0 ? t('{rate} fps', { rate: fpsFormat.format(fps) }) : '';
export const videoTier = (height, fps) => join(height > 0 && `${height}p`, frameRate(fps));

export function displaySummary(device) {
  if (device.display === true) {
    return join(outputNames[device.output] || t('Display detected'), device.connector, device.mode && message(device.mode));
  }
  if (device.display === false) {
    return device.display_status === 'missing' ? t('No display detected') : t('Display unavailable');
  }
  return t('Waiting for display check');
}

export function androidDisplayFacts(device, player) {
  const width = player?.osd_width;
  const height = player?.osd_height;
  const resolution = width > 0 && height > 0 ? `${dimension.format(width)} × ${dimension.format(height)}` : device.resolution;
  const refresh = player?.osd_refresh_hz || device.refresh;
  return [
    [t('Android OSD resolution'), resolution || t('Not reported')],
    [t('Android OSD refresh'), refresh > 0 ? t('{value} Hz', { value: fpsFormat.format(refresh) }) : t('Not reported')],
    [t('Physical output refresh'), t('Not reported by Android')],
  ];
}

export function androidPlaybackMetrics(player) {
  const rows = [];
  for (const [field, label] of androidCounters) {
    if (Number.isInteger(player[field])) rows.push([label, integer.format(player[field])]);
  }
  return rows;
}

export function androidRemoteHint() {
  return t('Android delivers physical remote keys to LineUp while the app is in the foreground.');
}

export function displayHelp(device) {
  switch (device.display_status) {
    case 'graphical session inaccessible':
      return t('Start LineUp from the local desktop session you want to use, then check outputs again.');
    case 'permission denied':
      return t('Check that the account running LineUp has access to the display, then check outputs again.');
    case 'busy':
      return t('Another app may be using the display. Start LineUp in the desktop session or free the display for direct use.');
    default:
      return t('For video, turn on the connected display and select its LineUp input, or start LineUp from a local desktop session. Audio can work without a screen.');
  }
}

export function cecSetupHint(cec) {
  if (cec === 'Disabled by --no-cec') return t('Restart LineUp without --no-cec to use a physical TV remote. The browser remote works without it.');
  return cec === 'No CEC adapter'
    ? t('No HDMI-CEC adapter detected on the LineUp device. Use the browser controls instead.')
    : t('To use your TV remote, enable HDMI-CEC in the TV settings (sometimes called VIERA Link) and select the HDMI input connected to LineUp.');
}

export function audioPath(output, device) {
  if (output === 'null') return t('Silent output');
  return join(output, device !== 'auto' && device);
}

// mpv's audio-device is a request, not proof of which PCM opened.
export function activeAudioOutput(player) {
  if (!hasPlayback(player.status) || !player.audio) return '';
  if (player.audio === 'null') return t('Silent output');
  return player.audio_sink || join(player.audio, t('Not reported'));
}

export function recommendationTitle(device) {
  if (device.recommended === 'audio') return t('Audio only');
  if (device.recommended === 'video') {
    return device.max_height > 0 ? t('Video up to {tier}', { tier: videoTier(device.max_height, device.fps) }) : t('Video');
  }
  return t('Checking playback capabilities…');
}

export function recommendationEvidence(device) {
  if (!device.recommended) return '';
  if (device.tested) return device.recommended === 'video' ? t('Video tested') : t('Audio output tested');
  if (device.tests?.length) return t('No test passed');
  return device.recommended === 'video' ? t('Estimated') : t('Not tested');
}

export function recommendedTrial(device) {
  if (device.recommended !== 'video') return null;
  return device.tests?.find((test) => test.status === 'passed'
    && test.name === device.recommended_codec && test.height === device.max_height && test.fps === device.fps);
}

export function benchmarkResultLabel(run) {
  if (run.recommended === 'video') {
    const trial = recommendedTrial(run);
    return join(recommendationTitle(run), codecName(run.recommended_codec), trial && decodingLabel(trial.hwdec, trial.hardware));
  }
  if (run.tests.some((test) => !test.name && test.status === 'passed')) return t('Audio verified; no video tier verified');
  return t('No video tier verified');
}

export function decoderIssueLabel(issue) {
  switch (issue) {
    case 'fallback': return t('Playback fell back from V4L2');
    case 'timeout': return t('V4L2 decoder initialization timed out');
    case 'startup': return t('V4L2 decoder could not start');
    case 'unavailable': return t('V4L2 decoder unavailable');
    case 'release': return t('Previous decoder could not be released');
    default: return '';
  }
}

export function trialFailureLabel(kind) {
  switch (kind) {
    case 'decoder_init': return t('Decoder initialization failed');
    case 'performance': return t('Playback did not meet performance limits');
    case 'output': return t('Playback output was not verified');
    case 'incomplete': return t('Playback measurement incomplete');
    default: return '';
  }
}

export function renderingLabel(path) {
  switch (path?.toLowerCase()) {
    case 'gpu': return t('GPU rendering');
    case 'software': return t('Software rendering (CPU)');
    case 'mixed': return t('Display plane with software rendering');
    case 'none': return t('No active display output');
    case 'unknown': return t('Rendering path unknown');
    default: return '';
  }
}

function hardwareDecoder(value) {
  return value && value !== 'no' && value !== 'null' ? value : '';
}

export function decodingLabel(hwdec, hardware) {
  const decoder = hardwareDecoder(hwdec);
  if (decoder) return t('Hardware decoding ({decoder})', { decoder });
  if (hardware === true) return t('Hardware decoding');
  if (hardware === false || hwdec === 'no') return t('Software decoding (CPU)');
  return t('Decoding path unknown');
}

export function playbackVideo(player) {
  if (!hasPlayback(player.status)) return false;
  return Boolean(player.width > 0 || player.height > 0 || player.profile || hardwareDecoder(player.hwdec)
    || (player.codec && player.audio_codec && player.codec !== player.audio_codec));
}

export function playbackDecoding(player, video) {
  if (video) return decodingLabel(player.hwdec);
  return hasPlayback(player.status) && player.status !== 'loading' && player.audio_codec ? t('Audio only') : '';
}

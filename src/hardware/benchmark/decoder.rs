use std::{collections::BTreeSet, path::PathBuf, process::Output};

use serde_json::{Value, json};

use super::{Measurement, Sample, V4L2_COPY, evaluate, renderer, string};

const METHOD: &str = "h264_v4l2m2m-v4l2m2m-copy";
const NO_AUDIO: &str = "No real audio output opened";
const NO_VIDEO: &str = "No real video output opened";
const UNSUPPORTED: &str = "mpv does not support the requested V4L2 H.264 decoder";
const DENIED: &str = "Opening the V4L2 H.264 decoder device was denied";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fallback,
    Timeout,
    Startup,
    Unavailable,
}

#[derive(Clone, Copy)]
pub(super) struct Issue {
    kind: Kind,
    pub detail: &'static str,
}

impl Issue {
    pub(super) fn code(self) -> &'static str {
        match self.kind {
            Kind::Fallback => "fallback",
            Kind::Timeout => "timeout",
            Kind::Startup => "startup",
            Kind::Unavailable => "unavailable",
        }
    }

    pub(super) fn transient(self) -> bool {
        self.kind != Kind::Unavailable
    }

    fn reason(self) -> &'static str {
        match self.kind {
            Kind::Fallback => "V4L2 hardware decoding was not confirmed",
            Kind::Timeout => "V4L2 playback attempt timed out",
            Kind::Startup => "V4L2 decoder could not start",
            Kind::Unavailable => "V4L2 decoder is unavailable",
        }
    }
}

#[derive(Default)]
struct Evidence {
    active: bool,
    left_stateful: bool,
    unavailable: Option<&'static str>,
    startup: Option<&'static str>,
    video_open: bool,
    audio_open: bool,
    video_error: bool,
    audio_error: bool,
}

impl Evidence {
    fn from_witness(witness: &[u8]) -> Self {
        // measure.lua records each event at most once in the private workspace.
        Self {
            active: witness.contains(&b'H'),
            unavailable: if witness.contains(&b'D') {
                Some(DENIED)
            } else if witness.contains(&b'U') {
                Some(UNSUPPORTED)
            } else {
                None
            },
            video_open: witness.contains(&b'F'),
            audio_open: witness.contains(&b'a'),
            audio_error: witness.contains(&b'A'),
            video_error: witness.contains(&b'V'),
            ..Self::default()
        }
    }

    fn record(&mut self, line: &str, stateful: bool) {
        let line = line.trim();
        let (source, msg) = line
            .strip_prefix('[')
            .and_then(|l| l.split_once("] "))
            .unwrap_or(("cplayer", line));
        let msg = msg.trim_start();
        if source == "cplayer" {
            self.video_open |= msg
                .strip_prefix("VO: [")
                .is_some_and(|s| !s.starts_with("null]"));
            self.audio_open |= msg
                .strip_prefix("AO: [")
                .is_some_and(|s| !s.starts_with("null]"));
            self.video_error |=
                msg.starts_with("Error opening/initializing the selected video_out");
            self.audio_error |= msg.starts_with("Could not open/initialize audio device");
        } else if source.starts_with("ao/") {
            self.audio_error |= msg.contains("Device busy")
                || msg.contains("Device or resource busy")
                || msg.contains("Permission denied");
        }
        if !stateful {
            return;
        }
        if source == "vd" || source.starts_with("vd/") {
            self.active |= msg == "Using hardware decoding (v4l2m2m-copy).";
            if msg
                .strip_prefix("Unsupported hwdec: ")
                .is_some_and(|s| s == METHOD || s == V4L2_COPY)
            {
                self.unavailable.get_or_insert(UNSUPPORTED);
            }
            if msg
                .strip_prefix("Attempting next decoding method after failure of ")
                .is_some_and(|s| s.trim_end_matches('.') == METHOD)
            {
                self.left_stateful = true;
                self.startup
                    .get_or_insert("mpv rejected the V4L2 H.264 decoder");
            }
        } else if source.starts_with("ffmpeg")
            && let Some(msg) = msg.strip_prefix("h264_v4l2m2m: ")
        {
            // Publish fixed descriptions, not ffmpeg's raw message (which can include paths).
            let detail = if msg.contains("Permission denied") {
                self.unavailable = Some(DENIED);
                None
            } else if msg.contains("Device or resource busy") {
                Some("The V4L2 H.264 decoder device was busy")
            } else if msg.starts_with("Could not find a valid device") {
                // The device probe can fail transiently even if a node was advertised.
                Some("FFmpeg could not open a V4L2 H.264 decoder device")
            } else if msg.contains("failed") || msg.contains("can't configure decoder") {
                Some("FFmpeg could not initialize its V4L2 H.264 decoder")
            } else {
                None
            };
            if self.startup.is_none() {
                self.startup = detail;
            }
        }
    }

    fn issue(&self, timed_out: bool, video_observed: bool) -> Option<Issue> {
        if self.active {
            return None;
        }
        let (kind, detail) = if let Some(detail) = self.unavailable {
            (Kind::Unavailable, detail)
        } else if video_observed || self.video_open {
            let detail = if timed_out {
                "mpv timed out after starting playback without confirming V4L2 H.264 decoding"
            } else {
                self.startup
                    .unwrap_or("Video played without confirming V4L2 H.264 decoding")
            };
            (Kind::Fallback, detail)
        } else if timed_out {
            (
                Kind::Timeout,
                "mpv timed out before confirming V4L2 H.264 decoding",
            )
        } else if let Some(detail) = self.startup {
            (Kind::Startup, detail)
        } else {
            return None;
        };
        Some(Issue { kind, detail })
    }
}

pub(in crate::hardware) fn smoke_detail(output: &Output) -> Option<&'static str> {
    let mut evidence = Evidence::default();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for line in stdout.lines().chain(stderr.lines()) {
        evidence.record(line, true);
    }
    evidence.unavailable.or(evidence.startup)
}

pub(super) struct Attempt<'a> {
    pub stateful: bool,
    pub sample: Option<Sample>,
    pub cores: usize,
    pub refresh: Option<f64>,
    pub require_full_size: bool,
    pub queued_seconds: Option<u64>,
    pub yu12: bool,
    pub label: &'a str,
}

impl Attempt<'_> {
    pub(super) fn finish(
        &self,
        output: Option<&Output>,
        witnessed: &[u8],
        paths: &mut BTreeSet<PathBuf>,
    ) -> (Value, Option<Issue>) {
        let mut evidence = Evidence::from_witness(witnessed);
        let mut result: Option<Measurement> = None;
        let mut gl = None;
        let stdout = output.map(|o| String::from_utf8_lossy(&o.stdout));
        let stderr = output.map(|o| String::from_utf8_lossy(&o.stderr));
        for line in stdout.iter().chain(stderr.iter()).flat_map(|s| s.lines()) {
            evidence.record(line, self.stateful);
            if gl.is_none() {
                gl = line
                    .split_once("GL_RENDERER='")
                    .and_then(|(_, s)| s.split_once('\''))
                    .map(|(name, _)| name);
            }
            if result.is_none()
                && let Some((_, data)) = line.split_once("LINEUP_MEASURE ")
            {
                result = serde_json::from_str(data).ok();
            }
        }
        let video = self.sample.is_some();
        let mut video_observed = false;
        let (mut reason, mut row) = if let Some(m) = result {
            let observed = [&m.first, &m.last];
            video_observed = observed.iter().any(|p| string(p.vo.as_deref()).is_some());
            if self.stateful {
                evidence.active |= observed
                    .iter()
                    .any(|p| p.hwdec.as_deref() == Some(V4L2_COPY));
            }
            let (mut reason, mut row) = evaluate(&m, self.sample, self.cores, self.refresh);
            if evidence.active && row["failure_kind"] == "incomplete" && m.end_reason != "eof" {
                // Initialization succeeded even if playback stopped too early to yield metrics.
                row["failure_kind"] = json!("performance");
            }
            if row["failure_kind"] != "output"
                && self.stateful
                && evidence.active
                && (evidence.left_stateful
                    || observed
                        .iter()
                        .any(|p| p.wall > 0.0 && p.hwdec.as_deref() != Some(V4L2_COPY)))
            {
                reason = Some("V4L2 hardware decoding did not stay active during playback".into());
                row["failure_kind"] = json!("performance");
            }
            if reason.is_none()
                && self.require_full_size
                && self.sample.is_some_and(|s| !m.has_full_size_video(s))
            {
                reason = Some("Full-size video output was not observed after startup".into());
                row["failure_kind"] = json!("output");
            }
            if let Some(seconds) = self.queued_seconds
                && reason.is_none()
            {
                if m.last.position < seconds as f64 - 0.3
                    || m.last.wall - m.first.wall < seconds as f64 - 2.2
                {
                    reason = Some("Did not complete sustained high-frame-rate playback".into());
                    row["failure_kind"] = json!("performance");
                } else if observed.iter().any(|p| {
                    p.vo.as_deref() != Some("drm") || p.hwdec.as_deref() != Some(V4L2_COPY)
                }) {
                    // The extra queue does not verify playback on a fallback path.
                    reason = Some("Queued playback did not use the DRM V4L2 path".into());
                    row["failure_kind"] = json!("performance");
                }
            }
            if self.require_full_size {
                row["presentation_size"] = json!({
                    "first": m.first.presentation_size,
                    "last": m.last.presentation_size,
                });
            }
            if video {
                let (name, render_path) = renderer(m.last.vo.as_deref(), gl, self.yu12);
                row["renderer"] = json!(name);
                row["render_path"] = json!(render_path);
            }
            for lib in m.dependencies {
                if let Some(parent) = lib.parent() {
                    paths.insert(parent.to_path_buf());
                }
                paths.insert(lib);
            }
            (reason, row)
        } else if let Some(output) = output {
            let (kind, reason) = if evidence.active && !output.status.success() {
                (
                    "performance",
                    "mpv exited after starting V4L2 hardware decoding",
                )
            } else {
                ("incomplete", "mpv did not report playback data")
            };
            (
                Some(format!("{reason} ({})", output.status)),
                json!({"failure_kind": kind}),
            )
        } else {
            let (kind, reason) = if evidence.active {
                (
                    "performance",
                    "mpv timed out after starting V4L2 hardware decoding",
                )
            } else {
                ("incomplete", "mpv timed out")
            };
            (Some(reason.into()), json!({"failure_kind": kind}))
        };
        if evidence.audio_error && !evidence.audio_open && row["audio"].is_null() {
            reason = Some(NO_AUDIO.into());
            row["failure_kind"] = json!("output");
        } else if video && evidence.video_error && !evidence.video_open && !video_observed {
            reason = Some(NO_VIDEO.into());
            row["failure_kind"] = json!("output");
        } else if reason.is_none()
            && let Some(output) = output.filter(|o| !o.status.success())
        {
            reason = Some(format!("mpv exited with {}", output.status));
            row["failure_kind"] = json!(if evidence.active {
                "performance"
            } else {
                "incomplete"
            });
        }
        // A connected display can still fail the refresh or full-size
        // check. A software fallback must not override that observation.
        let issue = if self.stateful && row["failure_kind"] != "output" {
            evidence.issue(output.is_none(), video_observed)
        } else {
            None
        };
        if let Some(issue) = issue {
            row["decoder_issue"] = json!(issue.code());
            row["decoder_detail"] = json!(issue.detail);
            row["v4l2_unavailable"] = json!(true);
            if reason.is_some() {
                row["failure_kind"] = json!("decoder_init");
                reason = Some(issue.reason().into());
            }
        }
        if let Some(s) = self.sample {
            row["width"] = json!(s.width);
        }
        row["label"] = json!(self.label);
        row["status"] = json!(if reason.is_none() { "passed" } else { "failed" });
        row["reason"] = json!(reason);
        (row, issue)
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

    use super::*;

    fn attempt() -> Attempt<'static> {
        Attempt {
            stateful: true,
            sample: Some(super::super::H264_720P30),
            cores: 2,
            refresh: Some(60.0),
            require_full_size: false,
            queued_seconds: None,
            yu12: false,
            label: "720p30",
        }
    }

    fn output(stdout: String, exit_code: i32) -> Output {
        Output {
            status: ExitStatus::from_raw(exit_code << 8),
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
        }
    }

    fn measurement(first: Option<&str>, last: Option<&str>) -> Value {
        json!({"end":"eof","max_stall":0.03,"av_samples":45,"av_p95":0.03,
            "first":{"wall":1.0,"position":0.7,"cpu":0.1,"busy":10000,"total":20000,
                "frame-drop-count":3,"decoder-frame-drop-count":1,"current-ao":"alsa","current-vo":"gpu","hwdec-current":first},
            "last":{"wall":6.2,"position":5.9,"cpu":2.0,"busy":11800,"total":22400,
                "frame-drop-count":3,"decoder-frame-drop-count":1,"current-ao":"alsa","current-vo":"gpu",
                "codec":"h264","width":1280,"height":720,"container-fps":30.0,"display-fps":59.94,"hwdec-current":last}})
    }

    #[test]
    fn silent_software_fallback_is_retryable_even_when_playback_passes() {
        let output = output(
            format!("[measure] LINEUP_MEASURE {}", measurement(None, None)),
            0,
        );
        let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
        assert_eq!(row["status"], "passed");
        assert_eq!(row["hardware"], false);
        assert!(row.get("failure_kind").is_none());
        assert_eq!(row["decoder_issue"], "fallback");
        assert_eq!(row["v4l2_unavailable"], true);
        assert!(issue.is_some_and(Issue::transient));
    }

    #[test]
    fn timeout_after_hardware_frame_is_not_startup_failure() {
        let (row, issue) = attempt().finish(None, b"H", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "performance");
        assert!(row.get("v4l2_unavailable").is_none());
        assert!(row.get("hwdec").is_none()); // Early witness is not a measured final path.
        assert!(issue.is_none());

        let (row, issue) = attempt().finish(None, b"", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "decoder_init");
        assert_eq!(row["decoder_issue"], "timeout");
        assert!(issue.is_some_and(Issue::transient));
    }

    #[test]
    fn timed_out_fallback_remains_a_decoder_startup_issue() {
        let (row, issue) = attempt().finish(None, b"F", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "decoder_init");
        assert_eq!(row["decoder_issue"], "fallback");
        assert!(issue.is_some_and(Issue::transient));
    }

    #[test]
    fn falling_back_midstream_cannot_pass_as_hardware_or_suppress_later_tiers() {
        let output = output(
            format!(
                "[measure] LINEUP_MEASURE {}",
                measurement(Some(V4L2_COPY), None)
            ),
            0,
        );
        let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
        assert_eq!(row["status"], "failed");
        assert_eq!(row["failure_kind"], "performance");
        assert_eq!(row["hardware"], false);
        assert!(row.get("v4l2_unavailable").is_none());
        assert!(issue.is_none());
    }

    #[test]
    fn early_hardware_frame_changes_an_unreported_playback_error_to_performance() {
        let output = output("[vd] Using hardware decoding (v4l2m2m-copy).\n[measure] LINEUP_MEASURE {\"end\":\"error\"}".into(), 1);
        let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "performance");
        assert!(row.get("v4l2_unavailable").is_none());
        assert!(issue.is_none());
    }

    #[test]
    fn confirmed_hardware_frame_drops_remain_a_performance_failure() {
        let mut m = measurement(Some(V4L2_COPY), Some(V4L2_COPY));
        m["last"]["frame-drop-count"] = json!(4);
        let output = output(format!("[measure] LINEUP_MEASURE {m}"), 0);
        let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "performance");
        assert_eq!(row["hwdec"], V4L2_COPY);
        assert!(row.get("v4l2_unavailable").is_none());
        assert!(issue.is_none());
    }

    #[test]
    fn decoder_rejection_and_permission_denial_are_permanent_but_device_busy_is_not() {
        for msg in [
            format!("[vd] Unsupported hwdec: {METHOD}"),
            "[ffmpeg/video] h264_v4l2m2m: /private/node: Permission denied".into(),
        ] {
            let output = output(msg, 1);
            let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
            assert_eq!(row["decoder_issue"], "unavailable");
            assert!(issue.is_some_and(|i| !i.transient()));
            assert!(!row.to_string().contains("/private/"));
        }

        let busy = output(
            "[ffmpeg/video] h264_v4l2m2m: /private/node: Device or resource busy".into(),
            1,
        );
        let (row, issue) = attempt().finish(Some(&busy), b"", &mut BTreeSet::new());
        assert_eq!(row["decoder_issue"], "startup");
        assert!(issue.is_some_and(Issue::transient));
        assert!(!row.to_string().contains("/private/"));
    }

    #[test]
    fn timeout_does_not_hide_evidence_of_a_permanent_decoder_or_output_failure() {
        let (row, issue) = attempt().finish(None, b"DF", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "decoder_init");
        assert_eq!(row["decoder_issue"], "unavailable");
        assert!(issue.is_some_and(|i| !i.transient()));

        let (row, issue) = attempt().finish(None, b"V", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "output");
        assert!(issue.is_none());
    }

    #[test]
    fn slow_display_is_not_credited_as_a_transient_decoder_failure() {
        let mut m = measurement(None, None);
        m["last"]["display-fps"] = json!(24);
        let output = output(format!("[measure] LINEUP_MEASURE {m}"), 0);
        let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "output");
        assert!(issue.is_none());
    }

    #[test]
    fn audio_diagnostics_ignore_measurement_counters() {
        let report = r#"[measure] LINEUP_MEASURE {"first":{"busy":123}}"#;
        let mut evidence = Evidence::default();
        evidence.record(report, true);
        assert!(!evidence.audio_error);

        let log = output(format!("[ao/alsa] Device busy\n{report}"), 1);
        let (row, issue) = attempt().finish(Some(&log), b"", &mut BTreeSet::new());
        assert_eq!(row["failure_kind"], "output");
        assert_eq!(row["reason"], NO_AUDIO);
        assert!(issue.is_none());
    }

    #[test]
    fn output_open_failure_and_missing_data_do_not_retry_the_decoder() {
        for (msg, category) in [
            (
                "[cplayer] Error opening/initializing the selected video_out (--vo) device.",
                "output",
            ),
            (
                "Could not open/initialize audio device -> no sound.",
                "output",
            ),
            ("[file] Failed to open /private/file", "incomplete"),
        ] {
            let output = output(msg.into(), 1);
            let (row, issue) = attempt().finish(Some(&output), b"", &mut BTreeSet::new());
            assert_eq!(row["failure_kind"], category);
            assert!(issue.is_none());
            assert!(!row.to_string().contains("/private/"));
        }
    }
}

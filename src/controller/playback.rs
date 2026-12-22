use serde::Serialize;
use serde_json::{Map, Number, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    Idle,
    Loading,
    Playing,
    Paused,
    Buffering,
    Error,
}

impl Status {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "idle" => Self::Idle,
            "loading" => Self::Loading,
            "playing" => Self::Playing,
            "paused" => Self::Paused,
            "buffering" => Self::Buffering,
            "error" => Self::Error,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Loading => "loading",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Buffering => "buffering",
            Self::Error => "error",
        }
    }
}

fn take<T>(
    fields: &mut Map<String, Value>,
    key: &str,
    decode: impl FnOnce(Value) -> Result<T, Value>,
) -> Option<T> {
    let (key, value) = fields.remove_entry(key)?;
    match decode(value) {
        Ok(value) => Some(value),
        Err(value) => {
            // Keep explicit null and unrecognized data on the wire without
            // treating either as a known measurement.
            fields.insert(key, value);
            None
        }
    }
}

macro_rules! scalar {
    ($variant:ident) => {
        |value| match value {
            Value::$variant(value) => Ok(value),
            value => Err(value),
        }
    };
}

fn decode_status(value: Value) -> Result<Status, Value> {
    value.as_str().and_then(Status::parse).ok_or(value)
}

fn decode_scenes(value: Value) -> Result<Vec<Option<Number>>, Value> {
    match value {
        Value::Array(values) if values.iter().all(|v| v.is_number() || v.is_null()) => Ok(values
            .into_iter()
            .map(|value| match value {
                Value::Number(number) => Some(number),
                _ => None,
            })
            .collect()),
        value => Err(value),
    }
}

fn measure(value: &Option<Number>) -> f64 {
    value.as_ref().and_then(Number::as_f64).unwrap_or_default()
}

fn seconds(fields: &mut Map<String, Value>, key: &str, time: f64) -> Option<Number> {
    let number = Number::from_f64(time);
    if number.is_none() {
        fields.insert(key.into(), Value::Null);
    }
    number
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StillStatus {
    #[default]
    Pending,
    Ready,
    Unavailable,
}

#[derive(Default)]
pub(super) struct StillReport {
    pub status: StillStatus,
    pub failed: bool,
    pub refreshing: bool,
    pub interval: Option<u64>,
    pub at: Option<u64>,
    pub source: Option<&'static str>,
}

impl StillReport {
    fn emit(&self, fields: &mut Map<String, Value>) {
        let status = match self.status {
            StillStatus::Pending => "pending",
            StillStatus::Ready => "ready",
            StillStatus::Unavailable => "unavailable",
        };
        fields.insert("live_still".into(), status.into());
        fields.insert("still_failed".into(), self.failed.into());
        fields.insert("still_refreshing".into(), self.refreshing.into());
        if let Some(interval) = self.interval {
            fields.insert("still_interval".into(), interval.into());
        }
        if let Some(at) = self.at {
            fields.insert("still_at".into(), at.into());
        }
        if let Some(source) = self.source {
            fields.insert("still_source".into(), source.into());
        }
    }
}

// List the typed fields once so decoding and publication cannot get out of
// sync. The remaining fields describe mpv/TV presentation and pass through as
// opaque metadata; controller decisions never index the public snapshot.
macro_rules! playback_fields {
    ($($field:ident: $type:ty = $decode:expr),* $(,)?) => {
        #[derive(Default)]
        pub(super) struct PlaybackReport {
            $($field: Option<$type>,)*
            still: Option<StillReport>,
            live_warning: Option<String>,
            extensions: Map<String, Value>,
        }

        impl PlaybackReport {
            pub(super) fn from_mpv(value: Value) -> Self {
                let Value::Object(mut extensions) = value else {
                    return Self::default();
                };
                Self {
                    $($field: take(&mut extensions, stringify!($field), $decode),)*
                    extensions,
                    ..Self::default()
                }
            }

            pub(super) fn snapshot(&self) -> Value {
                let mut fields = self.extensions.clone();
                $(if let Some(value) = &self.$field {
                    // A local transport override takes precedence over any
                    // unknown or explicit null value from the incoming event.
                    fields.insert(
                        stringify!($field).into(),
                        serde_json::to_value(value).expect("a playback field serializes to JSON"),
                    );
                })*
                if let Some(still) = &self.still {
                    still.emit(&mut fields);
                }
                if let Some(warning) = &self.live_warning {
                    fields.insert("live_warning".into(), Value::from(warning.as_str()));
                }
                Value::Object(fields)
            }
        }
    };
}

// Number keeps integer and fractional JSON measurements distinct without
// duplicating the clock, volume or decoder metrics.
playback_fields! {
    status: Status = decode_status,
    position: Number = scalar!(Number),
    duration: Number = scalar!(Number),
    volume: Number = scalar!(Number),
    seeking: bool = scalar!(Bool),
    width: Number = scalar!(Number),
    height: Number = scalar!(Number),
    fps: Number = scalar!(Number),
    dropped: Number = scalar!(Number),
    decoder_dropped: Number = scalar!(Number),
    avsync: Number = scalar!(Number),
    hwdec: String = scalar!(String),
    codec: String = scalar!(String),
    pixel_format: String = scalar!(String),
    cache_status: String = scalar!(String),
    scenes: Vec<Option<Number>> = decode_scenes,
    scene_window_end: Number = scalar!(Number),
}

impl PlaybackReport {
    pub(super) fn passive(
        status: Status,
        position: f64,
        duration: f64,
        volume: Option<Number>,
    ) -> Self {
        let mut extensions: Map<_, _> = ["decoder", "renderer", "audio", "preview"]
            .into_iter()
            .map(|key| (key.into(), Value::from("")))
            .collect();
        if volume.is_none() {
            extensions.insert("volume".into(), Value::Null);
        }
        Self {
            status: Some(status),
            position: seconds(&mut extensions, "position", position),
            duration: seconds(&mut extensions, "duration", duration),
            volume,
            width: Some(Number::from(0)),
            height: Some(Number::from(0)),
            fps: Some(Number::from(0)),
            dropped: Some(Number::from(0)),
            avsync: Some(Number::from(0)),
            hwdec: Some(String::new()),
            codec: Some(String::new()),
            cache_status: Some(String::new()),
            extensions,
            ..Self::default()
        }
    }

    pub(super) fn status(&self) -> Option<Status> {
        self.status
    }

    pub(super) fn same_status(&self, next: &Value) -> bool {
        self.status().map_or_else(
            || next == self.extensions.get("status").unwrap_or(&Value::Null),
            |status| next == status.as_str(),
        )
    }

    pub(super) fn set_status(&mut self, status: Status) {
        self.status = Some(status);
    }

    pub(super) fn position(&self) -> f64 {
        measure(&self.position)
    }

    pub(super) fn set_position(&mut self, position: f64) {
        self.position = seconds(&mut self.extensions, "position", position);
    }

    pub(super) fn duration(&self) -> f64 {
        measure(&self.duration)
    }

    pub(super) fn set_duration(&mut self, duration: f64) {
        self.duration = seconds(&mut self.extensions, "duration", duration);
    }

    pub(super) fn clear_live_clock(&mut self) {
        self.position = Some(Number::from(0));
        self.duration = Some(Number::from(0));
    }

    pub(super) fn set_volume(&mut self, volume: u64) {
        self.volume = Some(Number::from(volume));
    }

    pub(super) fn seeking(&self) -> bool {
        self.seeking.unwrap_or_default()
    }

    pub(super) fn mark_seeking(&mut self) {
        self.seeking = Some(true);
    }

    pub(super) fn height(&self) -> f64 {
        measure(&self.height)
    }

    pub(super) fn height_pixels(&self) -> Option<u64> {
        self.height.as_ref().and_then(Number::as_u64)
    }

    pub(super) fn dropped(&self) -> f64 {
        measure(&self.dropped).max(measure(&self.decoder_dropped))
    }

    pub(super) fn avsync(&self) -> f64 {
        measure(&self.avsync)
    }

    pub(super) fn cached(&self) -> bool {
        self.cache_status.as_deref() == Some("cached")
    }

    pub(super) fn set_cache_status(&mut self, status: &str) {
        self.cache_status = Some(status.into());
    }

    pub(super) fn scene_count(&self) -> usize {
        self.scenes.as_ref().map_or(0, Vec::len)
    }

    pub(super) fn scene_window_end(&self) -> usize {
        let count = self.scene_count();
        self.scene_window_end
            .as_ref()
            .and_then(Number::as_u64)
            .map_or(count, |end| count.min(end as usize))
    }

    pub(super) fn scene_position(&self, index: usize) -> Option<f64> {
        self.scenes.as_ref()?.get(index)?.as_ref()?.as_f64()
    }

    pub(super) fn h264_software_playing(&self) -> bool {
        self.status() == Some(Status::Playing)
            && !self.seeking()
            && self.hwdec.as_deref() == Some("no")
            && self.codec.as_deref().is_some_and(crate::source::h264_codec)
            && self
                .width
                .as_ref()
                .and_then(Number::as_u64)
                .is_some_and(|n| n > 0)
            && self.height_pixels().is_some_and(|n| n > 0)
            && measure(&self.fps) > 0.
            && self
                .pixel_format
                .as_deref()
                .is_none_or(|format| matches!(format, "yuv420p" | "yuvj420p" | "nv12"))
    }

    pub(super) fn set_live_warning(&mut self, warning: String) {
        self.live_warning = Some(warning);
    }

    pub(super) fn start_still(&mut self, warning: String) {
        self.still = Some(StillReport::default());
        self.set_live_warning(warning);
    }

    pub(super) fn still_mut(&mut self) -> &mut StillReport {
        self.still
            .as_mut()
            .expect("snapshot mode has a still report")
    }

    pub(super) fn update_still_audio(&mut self, next: Option<&mut Map<String, Value>>) {
        let mut running = next.filter(|next| {
            let status = next
                .get("status")
                .and_then(Value::as_str)
                .and_then(Status::parse);
            matches!(status, Some(Status::Playing | Status::Buffering))
                && next
                    .get("audio")
                    .and_then(Value::as_str)
                    .is_some_and(|audio| !audio.is_empty())
        });
        for field in [
            "audio",
            "audio_codec",
            "audio_channels",
            "audio_device",
            "audio_sink",
            "output_channels",
            "output_rate",
        ] {
            let value = running
                .as_mut()
                .and_then(|next| next.remove(field))
                .unwrap_or(Value::Null);
            if let Some(current) = self.extensions.get_mut(field) {
                *current = value;
            } else {
                self.extensions.insert(field.into(), value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn mpv_reports_keep_absence_null_zero_and_opaque_metadata_distinct() {
        let wire = json!({
            "status":"buffering", "position":0.0, "duration":null, "volume":0,
            "seeking":false, "scenes":[0,1.5,null], "scene_window_end":0,
            "render_path":"drm", "upstream_extension":{"state":[null,0]}
        });
        let report = PlaybackReport::from_mpv(wire.clone());
        assert_eq!(report.status(), Some(Status::Buffering));
        assert_eq!(report.position(), 0.);
        assert_eq!(report.duration(), 0.);
        assert_eq!(report.scene_count(), 3);
        assert_eq!(report.scene_window_end(), 0);
        assert_eq!(report.scene_position(1), Some(1.5));
        assert_eq!(report.scene_position(2), None);
        assert_eq!(report.snapshot(), wire);
    }

    #[test]
    fn passive_report_uses_legacy_defaults_without_inventing_transport_flags() {
        let report = PlaybackReport::passive(Status::Paused, 8.5, 0., None);
        assert_eq!(
            report.snapshot(),
            json!({
                "status":"paused", "position":8.5, "duration":0.0, "volume":null,
                "decoder":"", "renderer":"", "codec":"", "width":0, "height":0, "fps":0,
                "dropped":0, "avsync":0, "hwdec":"", "audio":"", "cache_status":"", "preview":""
            })
        );
    }

    #[test]
    fn transport_overrides_keep_the_active_report_metadata() {
        let mut report = PlaybackReport::from_mpv(json!({
            "status":"playing", "position":16.5, "duration":90.0, "volume":38.0,
            "fps":null, "preview":"Art", "scene_capture_ready":false
        }));
        report.set_status(Status::Paused);
        report.mark_seeking();
        report.set_position(28.5);
        report.set_volume(0);
        assert_eq!(
            report.snapshot(),
            json!({
                "status":"paused", "position":28.5, "duration":90.0, "volume":0,
                "seeking":true, "fps":null, "preview":"Art", "scene_capture_ready":false
            })
        );
        report.clear_live_clock();
        let live = report.snapshot();
        assert_eq!(live["position"], json!(0));
        assert_eq!(live["duration"], json!(0));
    }

    #[test]
    fn only_a_real_playing_h264_software_frame_reports_fallback() {
        let frame = json!({
            "status":"playing", "hwdec":"no", "codec":"h264",
            "width":1920, "height":1080, "fps":59.94, "pixel_format":"yuv420p"
        });
        assert!(PlaybackReport::from_mpv(frame.clone()).h264_software_playing());
        for (field, value) in [
            ("status", json!("loading")),
            ("status", json!("paused")),
            ("seeking", json!(true)),
            ("hwdec", json!("v4l2m2m-copy")),
            ("hwdec", Value::Null),
            ("codec", json!("vp9")),
            ("width", json!(0)),
            ("height", json!(0)),
            ("fps", Value::Null),
            ("fps", json!(0)),
            ("pixel_format", json!("yuv420p10le")),
        ] {
            let mut event = frame.clone();
            event[field] = value;
            assert!(
                !PlaybackReport::from_mpv(event).h264_software_playing(),
                "{field}"
            );
        }
    }
}

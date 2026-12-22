use std::{io, time::Duration};

use serde_json::Value;
use tokio::time::Instant;

use super::super::{Output, seconds};
use super::{
    Active, Align, Ass, AssUpdate, AudioSample, BODY_LAYER, Buttons, CONTENT, CachedAudioSample,
    Canvas, ConnectionQr, ControlRow, ControllerLink, DrawerLayout, GALLERY, Language, MARGIN,
    MARKS_LAYER, Mode, Mpv, Overlay, PANEL_RADIUS, PROGRESS_LAYER, Palette, Playback, PlaybackTime,
    Progress, Rect, StreamInfo, TRANSPORT_LAYER, Theme, Timeline, TitleUpdate, Tv, VIDEO_TEXT_X,
    Video, VideoHeader, VideoHud, VideoTransport, View, WIDTH, active_playlist,
    audio_display_position, audio_facts, audio_info_strip, fit,
    hud::{Gallery, ImageChanges, QueueCard, Welcome},
    library, live_warning, pairing, playback_status, playlist_name, queue_focus, reduced, send_ass,
    source_channel, stream_badges, text, transport_band, video_title_band,
};

struct Media<'a> {
    play: Playback,
    item: Option<&'a Value>,
    live: bool,
    yu12: bool,
    overlay: Overlay<'static>,
    position: f64,
    duration: f64,
    notice: Option<&'a str>,
}

impl Media<'_> {
    fn time(&self) -> PlaybackTime {
        if self.live {
            PlaybackTime::Live
        } else {
            PlaybackTime::new(self.position, self.duration)
        }
    }
}

#[derive(PartialEq, Eq)]
struct AudioHeading<S> {
    title: S,
    channel: S,
    upload_date: S,
    view_count: Option<u64>,
}

impl<S> AudioHeading<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> AudioHeading<T> {
        AudioHeading {
            title: f(&self.title),
            channel: f(&self.channel),
            upload_date: f(&self.upload_date),
            view_count: self.view_count,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioGallery<S> {
    Live(Option<S>),
    Recorded(Gallery),
}

#[derive(PartialEq, Eq)]
struct AudioBody<S> {
    canvas: Canvas,
    theme: Theme,
    playlist: Option<S>,
    heading: AudioHeading<S>,
    gallery: AudioGallery<S>,
    queue: Option<QueueCard<S, 5>>,
}

impl<S> AudioBody<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> AudioBody<T> {
        AudioBody {
            canvas: self.canvas,
            theme: self.theme,
            playlist: self.playlist.as_ref().map(&f),
            heading: self.heading.map_text(&f),
            gallery: match &self.gallery {
                AudioGallery::Live(warning) => AudioGallery::Live(warning.as_ref().map(&f)),
                AudioGallery::Recorded(gallery) => AudioGallery::Recorded(*gallery),
            },
            queue: self.queue.as_ref().map(|queue| queue.map_text(&f)),
        }
    }
}

#[derive(PartialEq, Eq)]
struct AudioStrip<S> {
    time: PlaybackTime,
    volume: u32,
    status: &'static str,
    notice: Option<S>,
}

impl<S> AudioStrip<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> AudioStrip<T> {
        AudioStrip {
            time: self.time,
            volume: self.volume,
            status: self.status,
            notice: self.notice.as_ref().map(&f),
        }
    }
}

impl<'a> AudioStrip<&'a str> {
    fn new(media: &Media<'a>) -> Self {
        Self {
            time: media.time(),
            volume: media.play.volume.round() as u32,
            status: if media.notice.is_none() {
                playback_status(&media.play, media.live, media.overlay.lang)
            } else {
                ""
            },
            notice: media.notice,
        }
    }

    fn draw(&self, body: &mut Ass, overlay: Overlay<'_>) {
        audio_info_strip(
            body,
            self.time,
            self.volume,
            self.notice.unwrap_or(self.status),
            self.notice.is_some(),
            overlay,
        );
    }
}

#[derive(PartialEq)]
struct IdleBody<S> {
    canvas: Canvas,
    theme: Theme,
    welcome: Welcome<S>,
    queue: Option<QueueCard<S, 8>>,
    playlist: Option<S>,
    remote_hint: Option<(u32, &'static str)>,
    notice: Option<S>,
}

impl<S> IdleBody<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> IdleBody<T> {
        IdleBody {
            canvas: self.canvas,
            theme: self.theme,
            welcome: self.welcome.map_text(&f),
            queue: self.queue.as_ref().map(|queue| queue.map_text(&f)),
            playlist: self.playlist.as_ref().map(&f),
            remote_hint: self.remote_hint,
            notice: self.notice.as_ref().map(&f),
        }
    }
}

struct Pairing<S> {
    canvas: Canvas,
    theme: Theme,
    link: ControllerLink<S>,
}

pub(super) struct Body(BodyLayout);

enum BodyLayout {
    Audio {
        layout: AudioBody<String>,
        static_len: usize,
        strip: Option<AudioStrip<String>>,
    },
    Idle(IdleBody<String>),
    Pairing(Pairing<String>),
    VideoHint(Canvas, Theme, &'static str),
}

#[derive(PartialEq, Eq)]
pub(super) struct Transport<S = String> {
    canvas: Canvas,
    theme: Theme,
    band: Option<OverlayStyle>,
    buttons: Option<Buttons<S>>,
    streams: StreamInfo,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OverlayStyle {
    video: bool,
    alpha: u8,
}

impl OverlayStyle {
    fn with_theme(self, theme: Theme, lang: Language) -> Overlay<'static> {
        Overlay {
            p: theme.palette(),
            video: self.video,
            alpha: self.alpha,
            lang,
        }
    }
}

impl Transport<&str> {
    fn draw(&self, lang: Language) -> Ass {
        let mut transport = Ass::new(self.canvas);
        let style = self.band.unwrap_or(OverlayStyle {
            video: false,
            alpha: 0,
        });
        let overlay = style.with_theme(self.theme, lang);
        if self.band.is_some() {
            transport_band(&mut transport, overlay);
        }
        if let Some(buttons) = &self.buttons {
            buttons.draw(&mut transport, overlay);
        }
        stream_badges(&mut transport, &self.streams, overlay);
        transport
    }
}

// The current queue row can change names without reconnecting a live feed.
fn playing_item<'a>(
    view: &View<'a>,
    active: Option<&'a Active>,
    play: &mut Playback,
    current: Option<usize>,
    playing: &mut Option<usize>,
) -> (Option<&'a Value>, bool) {
    let status = text(&view.state["player"], "status");
    let selected = if let Some(active) = active {
        let item = &active.load["item"];
        if library::live(item) {
            *playing = view.queue_index(&item["key"], current.or(*playing));
            playing.map(|i| &view.queue[i]).or(Some(item))
        } else {
            Some(item)
        }
    } else if matches!(status, "loading" | "paused") || view.tv["interacting"] == true {
        current.map(|i| &view.queue[i])
    } else {
        None
    };
    let live = selected.is_some_and(library::live);
    if live && active.is_none() && status == "paused" {
        play.status = "paused";
    }
    let item = selected
        .filter(|_| active.is_some() || status == "loading" || (live && status == "paused"));
    (item, live)
}

fn start_title_band(canvas: Canvas, theme: Theme, item: &Value, lang: Language) -> Ass {
    let mut body = Ass::new(canvas);
    let width = WIDTH - MARGIN - VIDEO_TEXT_X;
    let channel = text(item, "channel");
    video_title_band(
        &mut body,
        Overlay {
            p: theme.palette(),
            alpha: 0,
            video: true,
            lang,
        },
        0,
        text(item, "title"),
        width,
        (!channel.is_empty()).then_some((channel, width)),
    );
    body
}

impl Tv {
    pub(in crate::player) async fn prepare_video_overlay(
        &mut self,
        state: &Value,
        queue: &[Value],
        item: &Value,
        will_play: bool,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        if let Output::Drm {
            mode: Some(mode), ..
        } = &mpv.output
            && let Some((size, _)) = mode.split_once('@')
            && let Some((w, h)) = size.split_once('x')
            && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
            && w > 0
            && h > 0
        {
            let view = View::new(state, queue, (w, h));
            if will_play
                && !view.presenting
                && view.drawer.closed()
                && view.tv["interacting"] != true
                && view.tv["control"] != "pairing"
                && text(&state["player"], "live_still").is_empty()
                && self.start_title.key != text(item, "key")
                && !text(item, "title").trim().is_empty()
            {
                let body = start_title_band(view.canvas, view.theme, item, view.lang);
                // Install the real title before the first paused frame.
                // Computing the bounds warms libass and its glyphs while
                // the source opens, without waiting for a visible overlay.
                send_ass(BODY_LAYER, &body.0, body.1, AssUpdate::Prepare, mpv).await?;
                self.ass[BODY_LAYER] = body;
                self.start_title.prepared = Some((view.canvas, view.theme));
                return Ok(());
            }
        }
        // Even a hidden track initializes libass. Leave any interactive
        // overlay to the regular draw path once the real VO is configured.
        send_ass(BODY_LAYER, "", Canvas::default(), AssUpdate::Hide, mpv).await
    }

    pub(super) async fn playback(
        &mut self,
        view: &View<'_>,
        active: Option<&Active>,
        mut play: Playback,
        mpv: &mut Mpv,
        streams: impl FnOnce() -> StreamInfo,
    ) -> io::Result<()> {
        self.current_index = view.queue_index(&view.state["current"], self.current_index);
        let (item, live) = playing_item(
            view,
            active,
            &mut play,
            self.current_index,
            &mut self.playing_index,
        );
        let video = !matches!(play.video, Video::None);
        let starting = matches!(play.video, Video::Loading { .. });
        let yu12 = matches!(&mpv.output, Output::Drm { yu12: true, .. });
        let sparse = video && yu12 && play.status != "paused";
        let now = Instant::now();
        let motion = !reduced(view.settings);
        let fade = self.video_fade(view, now, video, motion && !starting && !yu12);
        let title_layout = (video
            && !live
            && fade == 255
            && view.drawer.closed()
            && view.tv["control"] != "pairing")
            .then_some((view.canvas, view.theme));
        if let Some(prepared) = self.start_title.prepared
            && let Some(layout) = title_layout
            && let Some(item) = item
            && matches!(play.status, "loading" | "buffering")
            && active.is_some_and(|active| !active.paused)
        {
            // Keep the prepared band on the paused first frame. The normal
            // title lifetime starts with actual playback, below.
            if prepared != layout {
                self.set_ass(
                    BODY_LAYER,
                    start_title_band(layout.0, layout.1, item, view.lang),
                    mpv,
                )
                .await?;
                self.start_title.prepared = Some(layout);
            }
            return Ok(());
        }
        self.start_title.prepared = None;
        let mut title = self.start_title.update(
            now,
            item.filter(|_| play.settled && !starting),
            title_layout,
        );
        if matches!(title, TitleUpdate::Unchanged) {
            // A static band still owns the screen during direct playback.
            if self.start_title.submitted {
                return Ok(());
            }
            title = item.map_or(TitleUpdate::Hidden, TitleUpdate::Draw);
        }
        self.start_title.submitted = false;
        // The playlist picker has no footer for the WebVTT captions to avoid.
        self.set_caption_position(
            view.canvas,
            video && fade < 255 && !view.drawer.playlists(),
            mpv,
        )
        .await?;
        let playback_keeps_awake = starting || video && (play.settled || sparse);
        let dimmed = !playback_keeps_awake && self.should_dim(view, now, play.status == "paused");
        let audio = !video && item.is_some();
        let combined_audio = audio && yu12 && !live;
        let position = active.filter(|_| !live).map_or(0.0, |a| a.position);
        let duration = if live {
            0.0
        } else if play.duration > 0.0 {
            play.duration
        } else {
            item.map_or(0.0, |item| seconds(&item["duration"]))
        };
        let media = Media {
            play,
            item,
            live,
            yu12,
            overlay: Overlay {
                p: view.theme.palette(),
                alpha: if video { fade } else { 0 },
                video,
                lang: view.lang,
            },
            position,
            duration,
            notice: view.tv["notice"]
                .as_str()
                .filter(|text| !text.is_empty() && view.state["device"]["reason"] != *text)
                .map(|notice| view.lang.message(notice)),
        };
        self.artwork(
            item.filter(|_| audio && !live)
                .and_then(|item| item["thumbnail"].as_str())
                .unwrap_or(""),
        )
        .await;
        self.scene_work(view.state, active, &media.play, dimmed, live)
            .await;

        let compact_video = sparse && fade < 255;
        if !video || fade == 255 {
            self.video_hud = None;
        }
        if audio && view.drawer.closed() && view.tv["control"] == "pairing" {
            return self.audio_pairing(view, mpv).await;
        }

        let mut images: ImageChanges = self
            .images
            .each_ref()
            .map(|image| image.is_some().then_some(None));
        let mut track = Timeline::for_view(view.theme, media.play.video, audio, duration, fade);
        let (layout, transport) = if video {
            let transport = if compact_video {
                self.playback_body = None;
                self.set_compact_video(view, &media, track.take(), mpv, streams)
                    .await?;
                None
            } else if fade < 255 {
                self.playback_body = None;
                let (progress, marks_changed) =
                    self.sample_track(view, if yu12 { track.take() } else { None }, position);
                let (hud, body_streams, transport) = self.video_overlays(view, &media, streams);
                self.set_video_hud(
                    hud,
                    body_streams,
                    media.time(),
                    progress,
                    marks_changed,
                    mpv,
                )
                .await?;
                transport
            } else {
                // The direct-video path has no transport and usually no ASS.
                self.set_hidden_video(view, &media, title, mpv).await?;
                None
            };
            (DrawerLayout::Video, transport)
        } else if let Some(item) = item {
            let gallery = if live {
                AudioGallery::Live(
                    (view.tv["interacting"] == true)
                        .then(|| live_warning(view.state, true, view.lang)),
                )
            } else {
                let (gallery, veil) =
                    Gallery::sample(self, view, motion && media.play.settled, &mut images);
                images[4] = self.shade_change(4, veil);
                AudioGallery::Recorded(gallery)
            };
            self.set_audio_body(view, &media, item, gallery, combined_audio, mpv)
                .await?;
            (
                DrawerLayout::Audio,
                Some(Transport {
                    canvas: view.canvas,
                    theme: view.theme,
                    band: Some(OverlayStyle {
                        video: false,
                        alpha: 0,
                    }),
                    buttons: (!view.drawer.playlists()).then(|| {
                        Buttons::new(
                            view.tv,
                            media.play.status,
                            ControlRow::Audio { compact: yu12 },
                            Mode::target(view.state, false),
                            true,
                            live,
                        )
                    }),
                    streams: streams(),
                }),
            )
        } else {
            self.set_idle_body(view, media.notice, mpv).await?;
            (
                DrawerLayout::Idle,
                (!view.drawer.playlists() && view.tv["interacting"] == true).then(|| Transport {
                    canvas: view.canvas,
                    theme: view.theme,
                    band: None,
                    buttons: Some(Buttons::new(
                        view.tv,
                        media.play.status,
                        ControlRow::Idle,
                        Mode::target(view.state, false),
                        true,
                        live,
                    )),
                    streams: StreamInfo::default(),
                }),
            )
        };
        images[5] = self.shade_change(
            5,
            dimmed.then_some((3, Rect(0, 0, view.dims.0, view.dims.1))),
        );
        self.set_playback_transport(transport, mpv).await?;
        if combined_audio {
            let settled = media.play.settled && !active.is_some_and(Active::seeking);
            self.set_combined_audio(view, &media, track, settled, mpv)
                .await?;
        } else {
            self.set_timeline(track, position, &view.state["segments"], view.canvas, mpv)
                .await?;
        }
        for (i, image) in images.into_iter().enumerate() {
            if let Some(image) = image {
                self.set_image(i, image, mpv).await?;
            }
        }
        self.show_drawer(view, layout, mpv).await?;
        self.start_title.submitted = true;
        Ok(())
    }

    fn video_fade(&mut self, view: &View<'_>, now: Instant, video: bool, animate: bool) -> u8 {
        // Idle controls must not carry their visibility over to a new video.
        if video && view.tv["interacting"] == true {
            self.last_visible = Some(now);
            0
        } else if video && animate {
            self.last_visible.map_or(255, |last| {
                (now.duration_since(last).as_millis() * 255 / 360).min(255) as u8
            })
        } else {
            if !video {
                self.last_visible = None;
            }
            255
        }
    }

    fn should_dim(&mut self, view: &View<'_>, now: Instant, paused: bool) -> bool {
        let dim_seconds = view.settings["dim_seconds"].as_u64().unwrap_or(300);
        dim_seconds != 0
            && view.drawer.closed()
            && view.tv["dimmed"].as_bool().unwrap_or_else(|| {
                let current = &view.state["current"];
                let volume = &view.settings["volume"];
                if !self
                    .activity
                    .as_ref()
                    .is_some_and(|(tv, key, level, was_paused)| {
                        (tv, key, level, *was_paused) == (view.tv, current, volume, paused)
                    })
                {
                    self.activity =
                        Some((view.tv.clone(), current.clone(), volume.clone(), paused));
                    self.last_activity = now;
                }
                self.last_activity.elapsed() >= Duration::from_secs(dim_seconds)
            })
    }

    async fn audio_pairing(&mut self, view: &View<'_>, mpv: &mut Mpv) -> io::Result<()> {
        // Artwork and dimming use bitmap overlays above the ASS layers.
        for id in 0..self.images.len() {
            self.set_image(id, None, mpv).await?;
        }
        self.set_playback_transport(None, mpv).await?;
        self.set_timeline(None, 0., &Value::Null, view.canvas, mpv)
            .await?;
        let candidate = Pairing {
            canvas: view.canvas,
            theme: view.theme,
            link: ControllerLink::new(view.state),
        };
        if !self.failed_ass[BODY_LAYER]
            && let Some(Body(BodyLayout::Pairing(last))) = &self.playback_body
            && candidate.canvas == last.canvas
            && candidate.theme == last.theme
            && candidate.link == last.link.map_text(String::as_str)
        {
            return Ok(());
        }
        let mut body = Ass::new(candidate.canvas);
        pairing(
            &mut body,
            &candidate.link,
            &mut self.qr,
            candidate.theme.palette(),
            view.lang,
        );
        self.set_ass(BODY_LAYER, body, mpv).await?;
        self.playback_body = Some(Body(BodyLayout::Pairing(Pairing {
            canvas: candidate.canvas,
            theme: candidate.theme,
            link: candidate.link.map_text(|s| (*s).into()),
        })));
        Ok(())
    }

    fn sample_track(
        &mut self,
        view: &View<'_>,
        track: Option<Timeline>,
        at: f64,
    ) -> (Option<Progress>, bool) {
        let Some(track) = track else {
            return (None, false);
        };
        let progress = track.progress(at, view.canvas);
        let changed = self
            .marks
            .update_layout(track, &view.state["segments"], view.canvas.0);
        (Some(progress), changed)
    }

    async fn set_compact_video(
        &mut self,
        view: &View<'_>,
        media: &Media<'_>,
        track: Option<Timeline>,
        mpv: &mut Mpv,
        streams: impl FnOnce() -> StreamInfo,
    ) -> io::Result<()> {
        // Use the display clock, not each moving rail pixel. Fill the rail at EOF.
        let at = if media.position < media.duration {
            media.position.floor()
        } else {
            media.position
        };
        let (progress, marks_changed) = self.sample_track(view, track, at);
        self.set_video_hud(
            VideoHud::new(view, media.item, &media.play, media.live),
            if view.drawer.playlists() {
                StreamInfo::default()
            } else {
                streams()
            },
            media.time(),
            progress,
            marks_changed,
            mpv,
        )
        .await
    }

    async fn set_combined_audio(
        &mut self,
        view: &View<'_>,
        media: &Media<'_>,
        track: Option<Timeline>,
        settled: bool,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let at = audio_display_position(
            media.position,
            media.duration,
            settled,
            self.audio_sample.as_ref().map(|shown| shown.position),
            self.time_floor,
        );
        let (progress, marks_changed) = self.sample_track(view, track, at);
        let sample = AudioSample {
            theme: view.theme,
            time: PlaybackTime::new(at, media.duration),
            progress,
            marks: progress.and_then(|progress| self.marks.view(progress, view.canvas)),
            volume: media.play.volume.round() as u32,
            status: if media.notice.is_none() {
                playback_status(&media.play, false, view.lang)
            } else {
                ""
            },
        };
        if !self.failed_ass[PROGRESS_LAYER]
            && !self.failed_ass[MARKS_LAYER]
            && self.ass[PROGRESS_LAYER].1 == view.canvas
            && !marks_changed
            && let Some(shown) = self
                .audio_sample
                .as_mut()
                .filter(|shown| shown.sample == sample && shown.notice.as_deref() == media.notice)
        {
            shown.position = at;
            return Ok(());
        }

        // Commit the clock and rail together, without redrawing the artwork,
        // queue, or transport on each playback update.
        let mut strip = Ass::new(view.canvas);
        audio_info_strip(
            &mut strip,
            sample.time,
            sample.volume,
            media.notice.unwrap_or(sample.status),
            media.notice.is_some(),
            media.overlay,
        );
        if let Some(progress) = sample.progress {
            progress.append(&mut strip);
        }
        if let Some(marks) = sample.marks {
            marks.append(&mut strip, &self.marks.spans);
        }
        self.set_ass(PROGRESS_LAYER, strip, mpv).await?;
        self.set_ass(MARKS_LAYER, Ass::default(), mpv).await?;
        self.progress = None;
        self.marks.shown = None;
        self.audio_sample = Some(CachedAudioSample {
            sample,
            notice: media.notice.map(str::to_owned),
            position: at,
        });
        Ok(())
    }

    async fn set_audio_body(
        &mut self,
        view: &View<'_>,
        media: &Media<'_>,
        item: &Value,
        gallery: AudioGallery<&str>,
        combined_audio: bool,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let facts = if media.live {
            None
        } else {
            let key = &item["key"];
            let hint = self
                .current_index
                .filter(|&i| view.queue[i]["key"] == *key)
                .or(self.playing_index);
            self.playing_index = view.queue_index(key, hint);
            Some(self.playing_index.map_or(item, |i| &view.queue[i]))
        };
        let layout = AudioBody {
            canvas: view.canvas,
            theme: view.theme,
            playlist: (!view.drawer.playlists()).then(|| playlist_name(view.tv, view.lang)),
            heading: AudioHeading {
                title: item["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| view.lang.tr("Now playing")),
                channel: source_channel(item, media.live, view.lang),
                upload_date: facts.map_or("", |item| text(item, "upload_date")),
                view_count: facts.and_then(|item| item["view_count"].as_u64()),
            },
            gallery,
            queue: view
                .drawer
                .closed()
                .then(|| QueueCard::new(view, self.current_index)),
        };
        let strip = (!combined_audio).then(|| AudioStrip::new(media));
        if !self.failed_ass[BODY_LAYER]
            && let Some(Body(BodyLayout::Audio {
                layout: shown,
                static_len,
                strip: previous,
            })) = &mut self.playback_body
            && shown.map_text(String::as_str) == layout
        {
            if previous
                .as_ref()
                .map(|strip| strip.map_text(String::as_str))
                == strip
            {
                return Ok(());
            }
            // Ordinary audio ticks only change the clock/volume strip. Keep the
            // artwork, heading and clip card in libass' existing ASS buffer.
            let body = &mut self.ass[BODY_LAYER];
            body.0.truncate(*static_len);
            if let Some(strip) = &strip {
                strip.draw(body, media.overlay);
            }
            self.submit_ass_buffer(BODY_LAYER, mpv).await?;
            if let Some(Body(BodyLayout::Audio {
                strip: previous, ..
            })) = &mut self.playback_body
            {
                *previous = strip.as_ref().map(|strip| strip.map_text(|s| (*s).into()));
            }
            return Ok(());
        }
        let mut body = Ass::new(layout.canvas);
        layout.draw(&mut body, media.overlay);
        let static_len = body.0.len();
        if let Some(strip) = &strip {
            strip.draw(&mut body, media.overlay);
        }
        self.set_ass(BODY_LAYER, body, mpv).await?;
        self.playback_body = Some(Body(BodyLayout::Audio {
            layout: layout.map_text(|s| (*s).into()),
            static_len,
            strip: strip.as_ref().map(|strip| strip.map_text(|s| (*s).into())),
        }));
        Ok(())
    }

    async fn set_idle_body(
        &mut self,
        view: &View<'_>,
        notice: Option<&str>,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let hud = IdleBody {
            canvas: view.canvas,
            theme: view.theme,
            welcome: Welcome::new(view),
            queue: view
                .drawer
                .closed()
                .then(|| QueueCard::new(view, self.current_index)),
            playlist: (!view.drawer.playlists()).then(|| playlist_name(view.tv, view.lang)),
            remote_hint: view.drawer.closed().then(|| {
                let empty = view.queue.is_empty();
                let y = if empty { 204 } else { 532 };
                let hint = if view.tv["interacting"] != true {
                    match view.state["device"]["cec"].as_str() {
                        Some("No CEC adapter" | "Disabled by --no-cec") => {
                            view.lang.tr("Browser: Open TV screen for controls.")
                        }
                        _ => view.lang.tr("TV remote: Press Menu or Back for controls."),
                    }
                } else if empty {
                    view.lang.tr("Choose Playlists to browse saved lists.")
                } else if queue_focus(view.tv, view.queue.len()).is_some() {
                    view.lang.tr("←  Controls")
                } else {
                    view.lang
                        .tr("↓  Clips   ·   ← / →  Controls   ·   OK  Select")
                };
                (y, hint)
            }),
            notice,
        };
        if !self.failed_ass[BODY_LAYER]
            && let Some(Body(BodyLayout::Idle(shown))) = &self.playback_body
            && shown.map_text(String::as_str) == hud
        {
            return Ok(());
        }
        let body = hud.draw(&mut self.qr, view.lang);
        self.set_ass(BODY_LAYER, body, mpv).await?;
        self.playback_body = Some(Body(BodyLayout::Idle(hud.map_text(|s| (*s).into()))));
        Ok(())
    }

    async fn set_playback_transport(
        &mut self,
        transport: Option<Transport<&str>>,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let Some(transport) = transport else {
            self.set_ass(TRANSPORT_LAYER, Ass::default(), mpv).await?;
            self.playback_transport = None;
            return Ok(());
        };
        if !self.failed_ass[TRANSPORT_LAYER]
            && self.playback_transport.as_ref().is_some_and(|shown| {
                shown.canvas == transport.canvas
                    && shown.theme == transport.theme
                    && shown.band == transport.band
                    && shown.streams == transport.streams
                    && shown
                        .buttons
                        .as_ref()
                        .map(|buttons| buttons.map_text(String::as_str))
                        == transport.buttons
            })
        {
            return Ok(());
        }
        self.set_ass(TRANSPORT_LAYER, transport.draw(self.lang), mpv)
            .await?;
        self.playback_transport = Some(Transport {
            canvas: transport.canvas,
            theme: transport.theme,
            band: transport.band,
            buttons: transport
                .buttons
                .as_ref()
                .map(|buttons| buttons.map_text(|s| (*s).into())),
            streams: transport.streams,
        });
        Ok(())
    }

    async fn set_hidden_video(
        &mut self,
        view: &View<'_>,
        media: &Media<'_>,
        title: TitleUpdate<'_>,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let opaque = Overlay {
            alpha: 0,
            ..media.overlay
        };
        if let TitleUpdate::Draw(item) = title {
            let body = start_title_band(view.canvas, view.theme, item, view.lang);
            self.set_ass(BODY_LAYER, body, mpv).await?;
            self.playback_body = None;
            return Ok(());
        }
        let status = match (media.live, media.play.status, media.play.video) {
            (true, "paused", _) => Some(view.lang.tr("Live feed paused · Play reconnects")),
            (true, _, Video::Loading { hint: true }) => Some(view.lang.tr("Opening live feed…")),
            (false, _, Video::Loading { hint: true }) => Some(view.lang.tr("Loading video…")),
            _ => None,
        };
        let Some(status) = status else {
            self.set_ass(BODY_LAYER, Ass::default(), mpv).await?;
            self.playback_body = None;
            return Ok(());
        };
        if !self.failed_ass[BODY_LAYER]
            && let Some(Body(BodyLayout::VideoHint(canvas, theme, shown))) = &self.playback_body
            && (*canvas, *theme, *shown) == (view.canvas, view.theme, status)
        {
            return Ok(());
        }
        let mut body = Ass::new(view.canvas);
        opaque.text(
            &mut body,
            Rect(MARGIN, 34, 540, 36),
            25,
            status,
            opaque.p.text,
            Align::Left,
        );
        self.set_ass(BODY_LAYER, body, mpv).await?;
        self.playback_body = Some(Body(BodyLayout::VideoHint(view.canvas, view.theme, status)));
        Ok(())
    }

    fn video_overlays<'a>(
        &self,
        view: &View<'a>,
        media: &Media<'a>,
        streams: impl FnOnce() -> StreamInfo,
    ) -> (VideoHud<&'a str>, StreamInfo, Option<Transport<&'a str>>) {
        let focus = queue_focus(view.tv, view.queue.len());
        let picker = view.drawer.playlists();
        let buttons = (!picker).then(|| {
            Buttons::new(
                view.tv,
                media.play.status,
                ControlRow::Video { compact: false },
                Mode::target(view.state, true),
                view.tv["interacting"] == true,
                media.live,
            )
        });
        let streams = if picker {
            StreamInfo::default()
        } else {
            streams()
        };
        let (body_controls, body_streams, transport) = if media.yu12 {
            (
                buttons.map_or(VideoTransport::External, VideoTransport::Controls),
                streams,
                None,
            )
        } else {
            (
                VideoTransport::External,
                StreamInfo::default(),
                (!picker).then_some(Transport {
                    canvas: view.canvas,
                    theme: view.theme,
                    band: Some(OverlayStyle {
                        video: true,
                        alpha: media.overlay.alpha,
                    }),
                    buttons,
                    streams,
                }),
            )
        };
        let hud = VideoHud {
            canvas: view.canvas,
            theme: view.theme,
            alpha: media.overlay.alpha,
            header: VideoHeader::new(
                media.item,
                &media.play,
                !view.queue.is_empty() && focus.is_none() && !picker,
                media.live,
                live_warning(view.state, media.live, view.lang),
                playlist_name(view.tv, view.lang),
                view.lang,
            ),
            queue: (focus.is_some() && view.drawer.closed())
                .then(|| QueueCard::new(view, self.current_index)),
            transport: body_controls,
        };
        (hud, body_streams, transport)
    }
}

impl AudioBody<&str> {
    fn draw(&self, body: &mut Ass, overlay: Overlay<'_>) {
        let p = overlay.p;
        body.background(p.background);
        body.text(
            Rect(MARGIN, 32, 620, 26),
            19,
            if matches!(self.gallery, AudioGallery::Live(_)) {
                overlay.lang.tr("LINEUP  /  LIVE STREAM")
            } else {
                overlay.lang.tr("LINEUP  /  LISTENING")
            },
            p.accent,
            0,
        );
        if let Some(playlist) = self.playlist {
            active_playlist(body, Rect(752, 24, 474, 34), playlist, overlay);
        }
        self.heading
            .draw(body, self.playlist.is_none(), p, overlay.lang);
        match self.gallery {
            AudioGallery::Live(warning) => {
                body.rounded(GALLERY, PANEL_RADIUS, p.panel, 0);
                let Rect(x, y, w, h) = GALLERY;
                Mode::Audio
                    .icon()
                    .draw(body, x + w / 2, y + h / 2, p.accent, 0);
                if let Some(warning) = warning {
                    let area = Rect(x + 24, y + h / 2 + 32, w - 48, 32);
                    body.aligned_text(
                        area,
                        20,
                        &fit(warning, area.2, 20),
                        p.accent,
                        0,
                        Align::Center,
                    );
                }
            }
            AudioGallery::Recorded(gallery) => gallery.draw(body, p, overlay.lang),
        }
        if let Some(queue) = &self.queue {
            queue.draw(body, Rect(828, 183, 398, 310), overlay);
        }
    }
}

impl AudioHeading<&str> {
    fn draw(&self, body: &mut Ass, picker: bool, p: &Palette, lang: Language) {
        let title_width = if picker { GALLERY.2 } else { CONTENT };
        let title_height = body.paragraph(
            Rect(MARGIN, 58, title_width, 88),
            40,
            44,
            self.title,
            p.text,
            0,
        );
        let facts = audio_facts(self.upload_date, self.view_count, lang);
        let channel = self.channel;
        let y = 60 + title_height;
        if channel.is_empty() {
            body.fit_text(Rect(MARGIN, y, title_width, 28), 20, &facts, p.muted, 0);
        } else {
            let facts_width = if picker { 340 } else { 540 };
            let channel_width = if facts.is_empty() {
                title_width
            } else {
                title_width - facts_width - 24
            };
            body.fit_text(Rect(MARGIN, y, channel_width, 28), 22, channel, p.muted, 0);
            if !facts.is_empty() {
                body.right(
                    Rect(MARGIN + title_width - facts_width, y, facts_width, 28),
                    20,
                    &facts,
                    p.muted,
                    0,
                );
            }
        }
    }
}

impl IdleBody<&str> {
    fn draw(&self, qr: &mut ConnectionQr, lang: Language) -> Ass {
        let mut body = Ass::new(self.canvas);
        let p = self.theme.palette();
        let overlay = Overlay {
            p,
            alpha: 0,
            video: false,
            lang,
        };
        self.welcome.draw(&mut body, qr, p, lang);
        if let Some(queue) = &self.queue {
            queue.draw(&mut body, Rect(752, 67, 474, 463), overlay);
        }
        if let Some((y, hint)) = self.remote_hint {
            body.paragraph(Rect(769, y, 440, 44), 18, 22, hint, p.muted, 0);
        }
        if let Some(playlist) = self.playlist {
            active_playlist(&mut body, Rect(752, 19, 474, 34), playlist, overlay);
        }
        if let Some(notice) = self.notice {
            body.fit_text(Rect(MARGIN, 662, CONTENT, 28), 19, notice, p.accent, 0);
        }
        body
    }
}

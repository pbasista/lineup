use std::{io, time::Duration};

use serde_json::Value;
use tokio::time::Instant;

use crate::osd::panel;

use super::super::{Output, seconds};
use super::{
    Active, Align, Ass, AssUpdate, AudioPanel, AudioSample, BODY_LAYER, Buttons, CONTENT,
    CachedAudioSample, Canvas, ConnectionQr, ControlRow, ControllerLink, DrawerLayout, GALLERY,
    IDLE_PANEL_Y, Language, MARGIN, Mode, Mpv, Overlay, PANEL_RADIUS, PANEL_Y, PROGRESS_LAYER,
    Palette, Playback, PlaybackTime, Progress, Rect, StreamInfo, TRANSPORT_LAYER, Theme, Timeline,
    TitleUpdate, ToastLayout, Tv, Video, VideoHud, VideoPanel, View, active_playlist,
    audio_display_position, audio_facts, fit,
    hud::{Gallery, ImageChanges, QueueCard, Welcome},
    library, live_warning, pairing, panel_clock, panel_heading, panel_surface, playback_status,
    queue_focus, reduced, send_ass, source_channel, text,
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

impl<'a> Media<'a> {
    fn time(&self, position: f64) -> PlaybackTime {
        if self.live {
            PlaybackTime::Live
        } else {
            PlaybackTime::new(position, self.duration)
        }
    }

    fn audio_panel(&self, view: &View<'a>) -> AudioPanel<&'a str> {
        let title = self
            .item
            .map(|item| source_channel(item, view.lang))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| view.lang.tr("Now playing"));
        AudioPanel {
            title,
            warning: self.notice.unwrap_or_default(),
            status: playback_status(&self.play, self.live, view.lang),
            volume: self.play.volume.round() as u32,
            scene_focus: view.tv["scene_focus"].as_u64().is_some(),
            buttons: Buttons::new(
                view.tv,
                self.play.status,
                ControlRow::Audio,
                Mode::target(view.state, false),
                true,
                self.live,
            ),
        }
    }

    fn video_panel(&self, view: &View<'a>) -> VideoPanel<&'a str> {
        VideoPanel {
            warning: self
                .notice
                .unwrap_or_else(|| live_warning(view.state, self.live, view.lang)),
            status: playback_status(&self.play, self.live, view.lang),
            buttons: Buttons::new(
                view.tv,
                self.play.status,
                ControlRow::Video,
                Mode::target(view.state, true),
                view.tv["interacting"] == true,
                self.live,
            ),
        }
    }
}

#[derive(PartialEq, Eq)]
struct AudioHeading<S> {
    title: S,
    next: S,
    upload_date: S,
    view_count: Option<u64>,
}

impl<S> AudioHeading<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> AudioHeading<T> {
        AudioHeading {
            title: f(&self.title),
            next: f(&self.next),
            upload_date: f(&self.upload_date),
            view_count: self.view_count,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioGallery<S> {
    Picker,
    Live(Option<S>),
    Recorded(Gallery),
}

#[derive(PartialEq, Eq)]
struct AudioBody<S> {
    canvas: Canvas,
    theme: Theme,
    playlist: S,
    heading: Option<AudioHeading<S>>,
    gallery: AudioGallery<S>,
    queue: Option<QueueCard<S, 5>>,
}

impl<S> AudioBody<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> AudioBody<T> {
        AudioBody {
            canvas: self.canvas,
            theme: self.theme,
            playlist: f(&self.playlist),
            heading: self.heading.as_ref().map(|heading| heading.map_text(&f)),
            gallery: match &self.gallery {
                AudioGallery::Picker => AudioGallery::Picker,
                AudioGallery::Live(warning) => AudioGallery::Live(warning.as_ref().map(&f)),
                AudioGallery::Recorded(gallery) => AudioGallery::Recorded(*gallery),
            },
            queue: self.queue.as_ref().map(|queue| queue.map_text(&f)),
        }
    }
}

#[derive(PartialEq)]
struct IdleBody<S> {
    canvas: Canvas,
    theme: Theme,
    welcome: Option<Welcome<S>>,
    queue: Option<QueueCard<S, 8>>,
    playlist: Option<S>,
    remote_hint: Option<(u32, &'static str)>,
    notice: Option<(Rect, S)>,
}

impl<S> IdleBody<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> IdleBody<T> {
        IdleBody {
            canvas: self.canvas,
            theme: self.theme,
            welcome: self.welcome.as_ref().map(|welcome| welcome.map_text(&f)),
            queue: self.queue.as_ref().map(|queue| queue.map_text(&f)),
            playlist: self.playlist.as_ref().map(&f),
            remote_hint: self.remote_hint,
            notice: self.notice.as_ref().map(|(area, text)| (*area, f(text))),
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
    Audio(AudioBody<String>),
    Idle(IdleBody<String>),
    Pairing(Pairing<String>),
    VideoHint(Canvas, Theme, &'static str),
}

#[derive(PartialEq, Eq)]
pub(super) struct Transport<S = String> {
    canvas: Canvas,
    theme: Theme,
    style: OverlayStyle,
    panel: TransportPanel<S>,
    streams: StreamInfo,
}

#[derive(PartialEq, Eq)]
enum TransportPanel<S> {
    Audio(AudioPanel<S>),
    Video(VideoPanel<S>),
    Idle(Buttons<S>),
}

impl<S> TransportPanel<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> TransportPanel<T> {
        match self {
            Self::Audio(panel) => TransportPanel::Audio(panel.map_text(f)),
            Self::Video(panel) => TransportPanel::Video(panel.map_text(f)),
            Self::Idle(buttons) => TransportPanel::Idle(buttons.map_text(f)),
        }
    }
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
        let overlay = self.style.with_theme(self.theme, lang);
        match &self.panel {
            TransportPanel::Audio(panel) => {
                panel_surface(&mut transport, PANEL_Y, overlay);
                panel.draw(&mut transport, &self.streams, overlay);
            }
            TransportPanel::Video(panel) => {
                panel.draw(&mut transport, &self.streams, overlay);
            }
            TransportPanel::Idle(buttons) => {
                panel_surface(&mut transport, IDLE_PANEL_Y, overlay);
                let action = buttons.action(lang);
                panel_heading(
                    &mut transport,
                    IDLE_PANEL_Y - 3,
                    lang.tr("Playback controls"),
                    action.as_deref(),
                    overlay,
                );
                buttons.draw(&mut transport, overlay);
            }
        }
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
    let live = selected.is_some_and(library::live_playback);
    if live && active.is_none() && status == "paused" {
        play.status = "paused";
    }
    let item = selected
        .filter(|_| active.is_some() || status == "loading" || (live && status == "paused"));
    (item, live)
}

impl ToastLayout {
    fn new(view: &View<'_>) -> Self {
        Self {
            canvas: view.canvas,
            theme: view.theme,
            lang: view.lang,
        }
    }

    fn draw(self, item: &Value) -> Ass {
        let p = self.theme.palette();
        let mut body = Ass::new(self.canvas);
        let x = panel::linux(panel::INSET);
        let y = super::HEIGHT - panel::linux(122.0);
        let w = panel::linux(670.0);
        let h = panel::linux(90.0);
        body.rounded(Rect(x, y, w, h), panel::linux(12.0), p.panel, 255 - 229);
        let inset = panel::linux(18.0);
        let x = x + inset;
        let w = w - 2 * inset;
        body.fit_text(
            Rect(x, y + 14, w, 33),
            23,
            self.lang.tr("Now playing"),
            p.accent,
            0,
        );
        body.fit_text(Rect(x, y + 54, w, 50), 36, text(item, "title"), p.text, 0);
        body
    }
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
            && let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>())
            && w > 0
            && h > 0
        {
            let view = View::new(state, queue, (w, h).into());
            if will_play
                && !view.presenting
                && view.drawer.closed()
                && view.tv["interacting"] != true
                && view.tv["control"] != "pairing"
                && text(&state["player"], "live_still").is_empty()
                && self.start_title.key != text(item, "key")
                && !text(item, "title").trim().is_empty()
            {
                let layout = ToastLayout::new(&view);
                let body = layout.draw(item);
                // Install the toast before the first paused frame.
                // Computing the bounds warms libass and its glyphs while
                // the source opens, without waiting for a visible overlay.
                send_ass(BODY_LAYER, &body.0, body.1, AssUpdate::Prepare, mpv).await?;
                self.ass[BODY_LAYER] = body;
                self.start_title.prepared = Some(layout);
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
            .then(|| ToastLayout::new(view));
        if let Some(prepared) = self.start_title.prepared
            && let Some(layout) = title_layout
            && let Some(item) = item
            && matches!(play.status, "loading" | "buffering")
            && active.is_some_and(|active| !active.paused)
        {
            // Keep the prepared toast on the paused first frame. Its normal
            // lifetime starts with actual playback, below.
            if prepared != layout {
                self.set_ass(BODY_LAYER, layout.draw(item), mpv).await?;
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
            // The static toast is still the only overlay during direct playback.
            if self.start_title.submitted {
                return Ok(());
            }
            title = item.map_or(TitleUpdate::Hidden, TitleUpdate::Draw);
        }
        self.start_title.submitted = false;
        // Modal pickers have no playback footer for WebVTT captions to avoid.
        self.set_caption_position(
            view.canvas,
            video && fade < 255 && !view.drawer.modal(),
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
            let transport = if fade < 255 {
                self.playback_body = None;
                // Direct playback updates the rail with the display clock, not
                // every moving pixel. Keep the final fraction at EOF.
                let at = if sparse && position < duration {
                    position.floor()
                } else {
                    position
                };
                let (progress, marks_changed) =
                    self.sample_track(view, if yu12 { track.take() } else { None }, at);
                let (hud, body_streams, transport) = self.video_overlays(view, &media, streams);
                let time = hud.visible.then(|| media.time(position));
                self.set_video_hud(hud, body_streams, time, progress, marks_changed, mpv)
                    .await?;
                transport
            } else {
                // The direct-video path has no transport and usually no ASS.
                self.set_hidden_video(view, &media, title, mpv).await?;
                None
            };
            (DrawerLayout::Video, transport)
        } else if let Some(item) = item {
            let gallery = if view.drawer.modal() {
                AudioGallery::Picker
            } else if live {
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
            self.set_audio_body(view, &media, item, gallery, mpv)
                .await?;
            (
                DrawerLayout::Audio,
                (!view.drawer.modal()).then(|| Transport {
                    canvas: view.canvas,
                    theme: view.theme,
                    style: OverlayStyle {
                        video: false,
                        alpha: 0,
                    },
                    panel: TransportPanel::Audio(media.audio_panel(view)),
                    streams: streams(),
                }),
            )
        } else {
            self.set_idle_body(view, media.notice, mpv).await?;
            (
                DrawerLayout::Idle,
                (!view.drawer.modal() && view.tv["interacting"] == true).then(|| Transport {
                    canvas: view.canvas,
                    theme: view.theme,
                    style: OverlayStyle {
                        video: false,
                        alpha: 0,
                    },
                    panel: TransportPanel::Idle(Buttons::new(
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
        if audio {
            let settled = media.play.settled && !active.is_some_and(Active::seeking);
            self.set_audio_sample(view, &media, track, combined_audio, settled, mpv)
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

    async fn set_audio_sample(
        &mut self,
        view: &View<'_>,
        media: &Media<'_>,
        track: Option<Timeline>,
        combined: bool,
        settled: bool,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let at = if combined {
            audio_display_position(
                media.position,
                media.duration,
                settled,
                self.audio_sample.as_ref().map(|shown| shown.position),
                self.time_floor,
            )
        } else {
            media.position
        };
        let (progress, marks_changed) = self.sample_track(view, track, at);
        let marks = progress.and_then(|progress| self.marks.view(progress, view.canvas));
        let sample = AudioSample {
            theme: view.theme,
            time: (!view.drawer.modal()).then(|| media.time(at)),
            progress,
            marks: if combined { marks } else { None },
        };
        if self.failed_ass[PROGRESS_LAYER]
            || ((sample.time.is_some() || progress.is_some())
                && self.ass[PROGRESS_LAYER].1 != view.canvas)
            || (sample.marks.is_some() && marks_changed)
            || self
                .audio_sample
                .as_ref()
                .is_none_or(|shown| shown.sample != sample)
        {
            // The clock shares the lightweight rail overlay. The artwork,
            // queue, panel and buttons don't repaint as the position changes.
            let mut strip = Ass::new(view.canvas);
            if let Some(time) = sample.time {
                panel_clock(&mut strip, time, media.overlay);
            }
            if let Some(progress) = progress {
                progress.append(&mut strip);
            }
            if let Some(marks) = sample.marks {
                marks.append(&mut strip, &self.marks.spans);
            }
            self.set_ass(PROGRESS_LAYER, strip, mpv).await?;
            self.progress = None;
        }
        self.audio_sample = Some(CachedAudioSample {
            sample,
            position: at,
        });
        self.set_marks(if combined { None } else { marks }, mpv)
            .await
    }

    async fn set_audio_body(
        &mut self,
        view: &View<'_>,
        media: &Media<'_>,
        item: &Value,
        gallery: AudioGallery<&str>,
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
        let browsing = queue_focus(view.tv, view.queue.len()).is_some();
        let layout = AudioBody {
            canvas: view.canvas,
            theme: view.theme,
            playlist: text(view.tv, "playlist_name"),
            heading: (view.drawer.closed() && !browsing).then(|| AudioHeading {
                title: item["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| view.lang.tr("Now playing")),
                next: text(view.state, "next_title"),
                upload_date: facts.map_or("", |item| text(item, "upload_date")),
                view_count: facts.and_then(|item| item["view_count"].as_u64()),
            }),
            gallery,
            queue: (view.drawer.closed() && browsing)
                .then(|| QueueCard::new(view, self.current_index)),
        };
        if !self.failed_ass[BODY_LAYER]
            && let Some(Body(BodyLayout::Audio(shown))) = &self.playback_body
            && shown.map_text(String::as_str) == layout
        {
            return Ok(());
        }
        let mut body = Ass::new(layout.canvas);
        layout.draw(&mut body, media.overlay);
        self.set_ass(BODY_LAYER, body, mpv).await?;
        self.playback_body = Some(Body(BodyLayout::Audio(layout.map_text(|s| (*s).into()))));
        Ok(())
    }

    async fn set_idle_body(
        &mut self,
        view: &View<'_>,
        notice: Option<&str>,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let picker = view.drawer.modal();
        let hud = IdleBody {
            canvas: view.canvas,
            theme: view.theme,
            welcome: (!picker).then(|| Welcome::new(view)),
            queue: view
                .drawer
                .closed()
                .then(|| QueueCard::new(view, self.current_index)),
            playlist: (!picker).then(|| text(view.tv, "playlist_name")),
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
            notice: notice.filter(|_| !picker).map(|notice| {
                let area = if view.tv["interacting"] == true && !view.drawer.modal() {
                    Rect(MARGIN, 532, 690, 26)
                } else {
                    Rect(MARGIN, 662, CONTENT, 28)
                };
                (area, notice)
            }),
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
                    && shown.style == transport.style
                    && shown.streams == transport.streams
                    && shown.panel.map_text(String::as_str) == transport.panel
            })
        {
            return Ok(());
        }
        self.set_ass(TRANSPORT_LAYER, transport.draw(self.lang), mpv)
            .await?;
        self.playback_transport = Some(Transport {
            canvas: transport.canvas,
            theme: transport.theme,
            style: transport.style,
            panel: transport.panel.map_text(|s| (*s).into()),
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
            let body = ToastLayout::new(view).draw(item);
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
        let visible = !view.drawer.modal();
        let mut hud = VideoHud {
            canvas: view.canvas,
            theme: view.theme,
            alpha: media.overlay.alpha,
            visible,
            title: if visible {
                media
                    .item
                    .map(|item| text(item, "title").trim())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| view.lang.tr("Now playing"))
            } else {
                ""
            },
            panel: None,
            queue: (view.drawer.closed() && queue_focus(view.tv, view.queue.len()).is_some())
                .then(|| QueueCard::new(view, self.current_index)),
        };
        if !visible {
            return (hud, StreamInfo::default(), None);
        }
        let panel = media.video_panel(view);
        let streams = streams();
        if media.yu12 {
            hud.panel = Some(panel);
            (hud, streams, None)
        } else {
            let transport = Transport {
                canvas: view.canvas,
                theme: view.theme,
                style: OverlayStyle {
                    video: true,
                    alpha: media.overlay.alpha,
                },
                panel: TransportPanel::Video(panel),
                streams,
            };
            (hud, StreamInfo::default(), Some(transport))
        }
    }
}

impl AudioBody<&str> {
    fn draw(&self, body: &mut Ass, overlay: Overlay<'_>) {
        let p = overlay.p;
        body.background(p.background);
        match self.gallery {
            AudioGallery::Picker => return,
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
        super::lineup_mark(body, GALLERY.0, 24);
        body.text(Rect(99, 24, 140, 48), 37, "LineUp", p.text, 0);
        body.fit_text(
            Rect(241, 32, 500, 33),
            22,
            overlay.lang.tr("NOW LISTENING"),
            p.accent,
            0,
        );
        if !self.playlist.is_empty() {
            body.right(Rect(766, 32, 474, 33), 22, self.playlist, p.muted, 0);
        }
        if let Some(heading) = &self.heading {
            heading.draw(
                body,
                p,
                overlay.lang,
                matches!(self.gallery, AudioGallery::Live(_)),
            );
        }
        if let Some(queue) = &self.queue {
            body.rounded(super::AUDIO_DETAIL, PANEL_RADIUS, p.panel, 0);
            queue.draw(body, super::AUDIO_DETAIL, overlay);
        }
    }
}

impl AudioHeading<&str> {
    fn draw(&self, body: &mut Ass, p: &Palette, lang: Language, live: bool) {
        let Rect(x, _, w, _) = super::AUDIO_DETAIL;
        let mode = if live {
            lang.tr("Live")
        } else {
            lang.tr("Audio only")
        };
        body.fit_text(Rect(x, 124, w, 32), 23, mode, p.accent, 0);
        body.paragraph(Rect(x, 164, w, 92), 38, 46, self.title, p.text, 0);
        if !self.next.is_empty() {
            body.fit_text(
                Rect(x, 268, w, 36),
                25,
                &lang.fmt("Up next: {title}", &[("title", self.next)]),
                p.muted,
                0,
            );
        }
        let facts = audio_facts(self.upload_date, self.view_count, lang);
        body.fit_text(Rect(x, 314, w - 250, 26), 18, &facts, p.muted, 0);
    }
}

impl IdleBody<&str> {
    fn draw(&self, qr: &mut ConnectionQr, lang: Language) -> Ass {
        let mut body = Ass::new(self.canvas);
        let p = self.theme.palette();
        let Some(welcome) = &self.welcome else {
            body.background(p.background);
            return body;
        };
        let overlay = Overlay {
            p,
            alpha: 0,
            video: false,
            lang,
        };
        welcome.draw(&mut body, qr, p, lang);
        if let Some(queue) = &self.queue {
            queue.draw(&mut body, Rect(752, 67, 474, 463), overlay);
        }
        if let Some((y, hint)) = self.remote_hint {
            let area = Rect(769, y, 440, (IDLE_PANEL_Y - y).min(44));
            if area.3 < 44 {
                body.fit_text(
                    area,
                    super::text_size(hint, area.2, 18).max(15),
                    hint,
                    p.muted,
                    0,
                );
            } else {
                body.paragraph(area, 18, 22, hint, p.muted, 0);
            }
        }
        if let Some(playlist) = self.playlist {
            active_playlist(&mut body, Rect(752, 19, 474, 34), playlist, overlay);
        }
        if let Some((area, notice)) = self.notice {
            body.fit_text(area, 19, notice, p.accent, 0);
        }
        body
    }
}

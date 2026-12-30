use super::*;

// Only the bounded window on screen participates in the cache key. Queue
// metadata, thumbnails and rows outside this window do not affect its ASS.
#[derive(Clone, Copy, PartialEq, Eq)]
struct QueueRow<S> {
    title: S,
    channel: S,
}

#[derive(PartialEq, Eq)]
pub(super) struct QueueCard<S, const N: usize> {
    total: usize,
    start: usize,
    focus: Option<usize>,
    current: Option<usize>,
    rows: [Option<QueueRow<S>>; N],
}

impl<S, const N: usize> QueueCard<S, N> {
    pub(super) fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> QueueCard<T, N> {
        QueueCard {
            total: self.total,
            start: self.start,
            focus: self.focus,
            current: self.current,
            rows: self.rows.each_ref().map(|row| {
                row.as_ref().map(|row| QueueRow {
                    title: f(&row.title),
                    channel: f(&row.channel),
                })
            }),
        }
    }
}

impl<'a, const N: usize> QueueCard<&'a str, N> {
    pub(super) fn new(view: &View<'a>, current: Option<usize>) -> Self {
        let queue = view.queue;
        let focus = queue_focus(view.tv, queue.len());
        let start = osd::list_window(
            queue.len(),
            N,
            focus.or(current).unwrap_or(0),
            osd::Scroll::Lead(1),
        )
        .start;
        Self {
            total: queue.len(),
            start,
            focus,
            current: current.filter(|i| (start..start + N).contains(i)),
            rows: std::array::from_fn(|i| {
                queue.get(start + i).map(|item| QueueRow {
                    title: item["title"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| view.lang.tr("Untitled")),
                    channel: source_channel(item, library::live(item), view.lang),
                })
            }),
        }
    }

    pub(super) fn draw(&self, ass: &mut Ass, area: Rect, overlay: Overlay<'_>) {
        let Overlay {
            p,
            alpha,
            video,
            lang,
        } = overlay;
        let Rect(x, y, w, h) = area;
        let start = self.start;
        let end = (start + N).min(self.total);
        if video {
            ass.rounded(area, PANEL_RADIUS, p.panel, alpha);
        }
        ass.fit_text(
            Rect(x + 17, y + 13, w - 252, 26),
            19,
            lang.tr("CLIPS"),
            p.muted,
            alpha,
        );
        ass.rect(Rect(x + 17, y + 40, w - 34, 1), p.rail, alpha);
        if end > start {
            let range = if end < self.total || start > 0 {
                visible_range(lang, start, end, self.total)
            } else {
                self.total.to_string()
            };
            // Leave room for both ends of a range and the full queue count.
            ass.right(
                Rect(x + w - 234, y + 13, 218, 28),
                19,
                &range,
                p.muted,
                alpha,
            );
        } else {
            ass.text(
                Rect(x + 17, y + 61, w - 34, 35),
                23,
                lang.tr("No clips yet"),
                p.text,
                alpha,
            );
            let hint = lang.tr("Add a clip in the browser.");
            ass.text(
                Rect(x + 17, y + 99, w - 34, 28),
                text_size(hint, w - 34, 20),
                hint,
                p.muted,
                alpha,
            );
            return;
        }

        let navigation_h = if self.focus.is_some() { 26 } else { 0 };
        let row_h = (h - 52 - navigation_h) / N as u32;
        let (number_x, number_w, title_x) = if end > 999 {
            (17, 46, 69)
        } else {
            (23, 36, 61)
        };
        for (offset, item) in self.rows.iter().flatten().enumerate() {
            let i = start + offset;
            let top = y + 45 + offset as u32 * row_h;
            let row = Rect(x + 10, top, w - 20, row_h - if row_h < 50 { 3 } else { 6 });
            let focused = Some(i) == self.focus;
            let playing = Some(i) == self.current;
            if focused {
                ass.rounded_outline(row, 10, p.accent_well, alpha, Some(Stroke(2, p.accent)));
            } else if playing {
                ass.rounded(row, 10, p.raised, alpha);
            }
            if playing {
                ass.path(x + 24, top + 13, p.accent, alpha, "m 0 0 l 11 8 0 16");
            } else {
                ass.text(
                    Rect(x + number_x, top + 9, number_w, 26),
                    18,
                    &(i + 1).to_string(),
                    p.muted,
                    alpha,
                );
            }
            let QueueRow { title, channel } = *item;
            let text_x = x + title_x;
            let text_w = w - title_x - 16;
            if channel.is_empty() {
                ass.fit_text(Rect(text_x, top + 8, text_w, 28), 21, title, p.text, alpha);
            } else {
                ass.fit_text(Rect(text_x, top + 1, text_w, 25), 21, title, p.text, alpha);
                ass.fit_text(
                    Rect(text_x, top + if row_h < 50 { 22 } else { 24 }, text_w, 20),
                    17,
                    channel,
                    p.muted,
                    alpha,
                );
            }
        }
        if self.focus.is_some() {
            let navigation = lang.tr(CLIP_NAVIGATION);
            ass.text(
                Rect(x + 17, y + h - 25, w - 34, 24),
                text_size(navigation, w - 34, 17),
                navigation,
                p.accent,
                alpha,
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Recommendation {
    Video { height: u64, fps: f64 },
    Audio,
    NoAudio,
    Checking,
}

#[derive(Clone, Copy, PartialEq)]
struct Trial<S> {
    codec: S,
    hardware: bool,
    path: S,
    renderer: S,
}

impl<S> Trial<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> Trial<T> {
        Trial {
            codec: f(&self.codec),
            hardware: self.hardware,
            path: f(&self.path),
            renderer: f(&self.renderer),
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Welcome<S> {
    clients: u64,
    recommendation: Recommendation,
    tested: bool,
    reason: S,
    saved_mode: Option<Mode>,
    trial: Option<Trial<S>>,
    display: S,
    connection: ControllerLink<S>,
}

impl<S> Welcome<S> {
    pub(super) fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> Welcome<T> {
        Welcome {
            clients: self.clients,
            recommendation: self.recommendation,
            tested: self.tested,
            reason: f(&self.reason),
            saved_mode: self.saved_mode,
            trial: self.trial.as_ref().map(|trial| trial.map_text(&f)),
            display: f(&self.display),
            connection: self.connection.map_text(&f),
        }
    }
}

impl<'a> Welcome<&'a str> {
    pub(super) fn new(view: &View<'a>) -> Self {
        let device = &view.state["device"];
        let tested = device["tests"].as_array().into_iter().flatten();
        let trial = tested
            .clone()
            .find(|row| {
                row["name"] == device["recommended_codec"]
                    && row["name"].is_string()
                    && row["status"] == "passed"
            })
            .or_else(|| tested.into_iter().find(|row| row["vo"].is_string()));
        Self {
            clients: view.state["client_count"].as_u64().unwrap_or_default(),
            recommendation: match device["recommended"].as_str() {
                Some(_)
                    if device["audio"].as_array().is_some_and(Vec::is_empty)
                        && view.settings["audio_device"] == "auto" =>
                {
                    Recommendation::NoAudio
                }
                Some("video") => Recommendation::Video {
                    height: device["max_height"].as_u64().unwrap_or(0),
                    fps: device["fps"].as_f64().unwrap_or(0.0),
                },
                Some("audio") => Recommendation::Audio,
                _ => Recommendation::Checking,
            },
            tested: device["tested"] == true,
            reason: text(device, "reason"),
            saved_mode: match view.settings["mode"].as_str() {
                Some("audio") => Some(Mode::Audio),
                None | Some("auto") => None,
                _ => Some(Mode::Video),
            },
            trial: trial.map(|row| Trial {
                codec: row["name"]
                    .as_str()
                    .unwrap_or_else(|| view.lang.tr("video")),
                hardware: row["hardware"] == true,
                path: row["render_path"]
                    .as_str()
                    .unwrap_or_else(|| view.lang.tr("Unknown")),
                renderer: text(row, "renderer"),
            }),
            display: device["mode"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| view.lang.tr("mode unknown")),
            connection: ControllerLink::new(view.state),
        }
    }

    pub(super) fn draw(&self, ass: &mut Ass, qr: &mut ConnectionQr, p: &Palette, lang: Language) {
        let recommendation = match self.recommendation {
            Recommendation::Video { height, fps } => lang
                .fmt(
                    "Video up to {height}p · {fps} fps",
                    &[
                        ("height", &height.to_string()),
                        ("fps", &Decimal(fps, lang).to_string()),
                    ],
                )
                .into(),
            Recommendation::Audio => Cow::Borrowed(lang.tr("Audio with artwork")),
            Recommendation::NoAudio => lang.tr("No audio output detected").into(),
            Recommendation::Checking => lang.tr("Checking this device…").into(),
        };
        ass.background(p.background);
        ass.text(
            Rect(MARGIN, 36, 675, 28),
            21,
            lang.tr("MEDIA PLAYER"),
            p.accent,
            0,
        );
        lineup_mark(ass, MARGIN - 2, 76);
        ass.text(Rect(MARGIN + 58, 60, 617, 82), 65, "LineUp", p.text, 0);
        let color = if self.clients == 0 { p.muted } else { p.accent };
        ass.path(
            644,
            89,
            color,
            0,
            "m 9 1 b 15 1 15 10 9 10 3 10 3 1 9 1 \
             m 0 21 b 0 9 18 9 18 21 l 18 22 0 22 \
             m 15 2 b 23 0 24 11 15 10 17 8 17 4 15 2 \
             m 17 13 b 23 13 26 17 26 22 l 21 22 b 21 18 20 15 17 13",
        );
        ass.text(
            Rect(679, 88, 48, 34),
            25,
            &self.clients.to_string(),
            color,
            0,
        );
        ass.rect(Rect(MARGIN, 142, 674, 1), p.rail, 0);

        let address = self.connection.address();
        let has_qr = qr.draw(ass, address.qr_url(), (MARGIN + 13, 154), 4);
        let x = if has_qr { 252 } else { MARGIN + 24 };
        let w = 704 - x;
        let heading = address.heading(lang);
        ass.text(
            Rect(x, 156, w, 36),
            text_size(heading, w, 27),
            heading,
            p.text,
            0,
        );
        ass.paragraph(
            Rect(x, 197, w, 46),
            20,
            23,
            address.instructions(has_qr, lang),
            p.muted,
            0,
        );
        // A long custom name may not fit in the QR code. Keep the entire
        // manual address visible, using more of the left column if needed.
        let (size, line, lines) =
            if !has_qr && prefix(&address.url, w * 2, 21).0 < address.url.len() {
                (16, 21, 7)
            } else {
                (21, 26, 4)
            };
        let used = ass.paragraph(
            Rect(x, 244, w, line * lines),
            size,
            line,
            &address.url,
            p.accent,
            0,
        );
        if address.local {
            ass.paragraph(
                Rect(x, 282, w, 46),
                20,
                23,
                lang.tr(PHONE_SETUP),
                p.muted,
                0,
            );
        }
        let details_y = (244 + used + 12).max(335);
        ass.rect(Rect(MARGIN, details_y, 674, 1), p.rail, 0);
        ass.text(
            Rect(78, details_y + 12, 626, 24),
            18,
            if self.recommendation == Recommendation::NoAudio {
                lang.tr("CHECK AUDIO")
            } else if self.tested {
                lang.tr("VERIFIED RECOMMENDATION")
            } else {
                lang.tr("ESTIMATED RECOMMENDATION")
            },
            p.accent,
            0,
        );
        ass.text(
            Rect(78, details_y + 36, 626, 38),
            31,
            &recommendation,
            p.text,
            0,
        );
        let mut y = details_y + 75;
        y += ass.paragraph(
            Rect(78, y, 626, 42),
            18,
            21,
            &lang.diagnostic(self.reason),
            p.muted,
            0,
        );
        if let Some(mode) = self.saved_mode {
            ass.text(
                Rect(78, y + 2, 626, 23),
                18,
                if mode == Mode::Audio {
                    lang.tr("Saved override: Audio only")
                } else {
                    lang.tr("Saved override: Video")
                },
                p.text,
                0,
            );
            y += 24;
        }
        if let Some(Trial {
            codec,
            hardware,
            path,
            renderer,
        }) = self.trial
        {
            let codec = codec.to_uppercase();
            let path = lang.message(path);
            let renderer = lang.message(renderer);
            let detail = if hardware {
                lang.fmt(
                    "{codec} hardware decoding   ·   {path} rendering   {renderer}",
                    &[("codec", &codec), ("path", path), ("renderer", renderer)],
                )
            } else {
                lang.fmt(
                    "{codec} CPU decoding   ·   {path} rendering   {renderer}",
                    &[("codec", &codec), ("path", path), ("renderer", renderer)],
                )
            };
            ass.fit_text(Rect(78, y + 2, 626, 22), 17, &detail, p.accent, 0);
            y += 23;
        }
        ass.fit_text(
            Rect(78, y + 2, 626, 23),
            18,
            &lang.fmt(
                "Display: {mode}",
                &[("mode", &lang.diagnostic(self.display))],
            ),
            p.muted,
            0,
        );
    }
}

// Bitmap IDs 1–3 are reserved for the three scene cards. Sample the window
// once: async artwork and scene animation update images independently of ASS.
const SCENE_TILES: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
struct SceneTile {
    index: usize,
    second: u64,
    has_picture: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Gallery {
    count: usize,
    total: usize,
    focus: Option<u64>,
    has_art: bool,
    tiles: [Option<SceneTile>; SCENE_TILES],
}

pub(super) type ImageChanges = [Option<Option<Bitmap>>; 6];

impl Gallery {
    pub(super) fn sample(
        tv: &Tv,
        view: &View<'_>,
        animate: bool,
        images: &mut ImageChanges,
    ) -> (Self, Option<(usize, Rect)>) {
        let window = tv.scenes.window(animate);
        let count = window.len();
        let total = tv.scenes.len();
        let art = gallery_art(count);
        images[0] = Bitmap::picture_change(
            tv.images[0].as_ref(),
            tv.art.as_deref(),
            art.inset(10),
            view,
        );
        let mut veil = None;
        let mut tiles = [None; SCENE_TILES];
        for (i, scene) in window.enumerate() {
            let (thumbnail, _, _) = scene_regions(scene_card(count, i), count);
            let picture = scene.picture.map(|picture| picture.as_ref());
            let pixels = picture.map(|picture| {
                thumbnail
                    .pixels(view.canvas, view.dims)
                    .fit((picture.width, picture.height))
            });
            if let Some((ms, pixels)) = scene.animation_ms.filter(|&ms| ms < 300).zip(pixels) {
                veil = Some((ms / 100, pixels));
            }
            images[i + 1] = Bitmap::change(
                tv.images[i + 1].as_ref(),
                picture.zip(pixels).map(|(picture, pixels)| {
                    (&*picture.path, (picture.width, picture.height), pixels)
                }),
            );
            tiles[i] = Some(SceneTile {
                index: scene.index,
                second: scene.time as u64,
                has_picture: picture.is_some(),
            });
        }
        (
            Self {
                count,
                total,
                focus: view.tv["scene_focus"].as_u64(),
                has_art: tv.art.is_some(),
                tiles,
            },
            veil,
        )
    }

    pub(super) fn draw(self, body: &mut Ass, p: &Palette, lang: Language) {
        let Rect(x, y, w, h) = GALLERY;
        let art = gallery_art(self.count);
        let art_width = art.2;
        let count = self.count;
        let total = self.total;
        let focus = self.focus;
        if count > 0 {
            body.text(
                Rect(x + SCENE_COLUMN, y - 25, w - SCENE_COLUMN, 24),
                18,
                lang.tr("RECENT SCENES"),
                p.muted,
                0,
            );
            if focus.is_some() {
                body.right(
                    Rect(x + w - 110, y - 25, 110, 24),
                    17,
                    lang.tr("OK  Jump"),
                    p.accent,
                    0,
                );
            }
        }
        body.text(
            Rect(x, y - 25, art_width, 24),
            18,
            lang.tr("ARTWORK"),
            p.muted,
            0,
        );
        if self.has_art {
            body.rounded(art, PANEL_RADIUS, p.panel, 0);
        } else {
            Mode::Audio
                .icon()
                .draw(body, x + art_width / 2, y + h / 2 - 16, p.accent, 0);
            body.aligned_text(
                Rect(x, y + h / 2 + 9, art_width, 30),
                21,
                lang.tr("No artwork available"),
                p.muted,
                0,
                Align::Center,
            );
        }

        for (i, scene) in self.tiles.iter().flatten().enumerate() {
            if i == 0 && total > count {
                let x = x + w + 9;
                let thumb = (h as usize * count / total).max(20) as u32;
                let top = (h - thumb) as usize * scene.index / (total - count);
                body.rounded(Rect(x, y, 4, h), 2, p.rail, 0);
                body.rounded(
                    Rect(x, y + top as u32, 4, thumb),
                    2,
                    if focus.is_some() { p.accent } else { p.outline },
                    0,
                );
            }
            let card = scene_card(count, i);
            let focused = focus == Some(scene.index as u64);
            let (thumbnail, caption, index) = scene_regions(card, count);
            body.rounded_outline(
                card,
                PANEL_RADIUS,
                if focused { p.accent_well } else { p.panel },
                0,
                focused.then_some(Stroke(3, p.accent)),
            );
            body.fit_text(
                caption,
                22,
                &Clock(scene.second).to_string(),
                if focused { p.accent } else { p.text },
                0,
            );
            let number = format!("{} / {total}", scene.index + 1);
            if count > 1 {
                body.fit_text(index, 17, &number, p.muted, 0);
            } else {
                body.right(index, 17, &number, p.muted, 0);
            }

            if !scene.has_picture {
                let Rect(x, y, w, h) = thumbnail;
                Mode::Video
                    .icon()
                    .draw(body, x + w / 2, y + h / 2, p.muted, 0);
            }
        }
    }
}

fn gallery_art(count: usize) -> Rect {
    let Rect(x, y, w, h) = GALLERY;
    Rect(x, y, if count == 0 { w } else { ART_WIDTH }, h)
}

fn scene_regions(Rect(x, y, w, h): Rect, count: usize) -> (Rect, Rect, Rect) {
    if count > 1 {
        let top = y + (h - 48) / 2;
        (
            Rect(x + 10, y + 8, 140, h - 16),
            Rect(x + 164, top, w - 174, 27),
            Rect(x + 164, top + 26, w - 174, 22),
        )
    } else {
        (
            Rect(x + 10, y + 10, w - 20, h - 48),
            Rect(x + 14, y + h - 31, w / 2 - 14, 27),
            Rect(x + w / 2, y + h - 29, w / 2 - 14, 25),
        )
    }
}

#[derive(PartialEq, Eq)]
enum StillExtra<S> {
    Queue(QueueCard<S, 2>),
    Volume { level: u32, notice: S },
}

#[derive(PartialEq, Eq)]
pub(super) struct StillHud<S> {
    canvas: Canvas,
    theme: Theme,
    drawer: StillDrawer,
    unavailable: Option<&'static str>,
    title: S,
    warning: S,
    playlist: Option<S>,
    extra: Option<StillExtra<S>>,
    buttons: Option<Buttons<S>>,
}

impl<S> StillHud<S> {
    pub(super) fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> StillHud<T> {
        StillHud {
            canvas: self.canvas,
            theme: self.theme,
            drawer: self.drawer,
            unavailable: self.unavailable,
            title: f(&self.title),
            warning: f(&self.warning),
            playlist: self.playlist.as_ref().map(&f),
            extra: self.extra.as_ref().map(|extra| match extra {
                StillExtra::Queue(queue) => StillExtra::Queue(queue.map_text(&f)),
                StillExtra::Volume { level, notice } => StillExtra::Volume {
                    level: *level,
                    notice: f(notice),
                },
            }),
            buttons: self.buttons.as_ref().map(|buttons| buttons.map_text(&f)),
        }
    }
}

impl<'a> StillHud<&'a str> {
    pub(super) fn new(
        view: &View<'a>,
        drawer: StillDrawer,
        current: Option<usize>,
        unavailable: Option<&'static str>,
        volume_level: f64,
    ) -> Self {
        let tv = view.tv;
        let controls = matches!(drawer, StillDrawer::Controls | StillDrawer::Channel);
        Self {
            canvas: view.canvas,
            theme: view.theme,
            drawer,
            unavailable,
            title: current.map_or_else(
                || view.lang.tr("Camera snapshot"),
                |i| text(&view.queue[i], "title"),
            ),
            warning: live_warning(view.state, true, view.lang),
            playlist: controls.then(|| text(tv, "playlist_name")),
            extra: (drawer == StillDrawer::Controls).then(|| {
                if queue_focus(tv, view.queue.len()).is_some() {
                    StillExtra::Queue(QueueCard::new(view, current))
                } else {
                    StillExtra::Volume {
                        level: volume_level.round() as u32,
                        notice: text(tv, "notice"),
                    }
                }
            }),
            buttons: controls.then(|| {
                Buttons::new(
                    tv,
                    text(&view.state["player"], "status"),
                    ControlRow::Still,
                    Mode::target(view.state, false),
                    true,
                    true,
                )
            }),
        }
    }

    pub(super) fn draw(&self, lang: Language) -> Ass {
        let mut body = Ass::new(self.canvas);
        let p = self.theme.palette();
        let overlay = Overlay {
            p,
            alpha: 0,
            video: false,
            lang,
        };
        let drawer = self.drawer;
        let title = self.title;
        let warning = self.warning;
        if self.unavailable.is_some() {
            body.background(p.background);
            if drawer != StillDrawer::Playlists {
                for (y, h, size, label, color) in [
                    (169, 30, 22, lang.tr("STILL PREVIEW  /  NOT LIVE"), p.accent),
                    (212, 55, 40, title, p.text),
                    (294, 42, 28, self.unavailable.unwrap_or_default(), p.text),
                    (349, 33, 22, warning, p.muted),
                ] {
                    body.aligned_text(
                        Rect(MARGIN, y, CONTENT, h),
                        size,
                        &fit(label, CONTENT, size),
                        color,
                        0,
                        Align::Center,
                    );
                }
            }
        }
        if let Some(y) = drawer.cutoff() {
            photo_footer(&mut body, y, p.background, 0);
        }
        if drawer == StillDrawer::Playlists {
            body.text(
                Rect(MARGIN, 353, 535, 28),
                18,
                lang.tr("STILL PREVIEW  /  NOT LIVE"),
                p.accent,
                0,
            );
            let title_height = body.paragraph(Rect(MARGIN, 383, 535, 80), 34, 40, title, p.text, 0);
            let y = 391 + title_height;
            if self.unavailable.is_some() {
                body.text(
                    Rect(MARGIN, y, 535, 32),
                    22,
                    self.unavailable.unwrap_or_default(),
                    p.text,
                    0,
                );
            }
            body.paragraph(
                Rect(
                    MARGIN,
                    y + if self.unavailable.is_some() { 36 } else { 0 },
                    535,
                    54,
                ),
                20,
                27,
                warning,
                p.muted,
                0,
            );
        } else if drawer != StillDrawer::Hidden {
            active_playlist(
                &mut body,
                Rect(MARGIN, 514, 370, 34),
                self.playlist.unwrap_or_default(),
                overlay,
            );
            if self.unavailable.is_none() {
                body.fit_text(Rect(MARGIN, 552, 370, 36), 28, title, p.text, 0);
                body.paragraph(Rect(MARGIN, 594, 370, 78), 20, 26, warning, p.muted, 0);
            }
            if let Some(extra) = &self.extra {
                match extra {
                    StillExtra::Queue(queue) => {
                        queue.draw(&mut body, Rect(848, 516, 378, 174), overlay)
                    }
                    StillExtra::Volume { level, notice } => {
                        volume(&mut body, WIDTH - MARGIN, 543, *level, overlay);
                        body.fit_text(
                            Rect(854, 583, 372, 33),
                            20,
                            lang.message(notice),
                            p.accent,
                            0,
                        );
                    }
                }
            }
            if let Some(buttons) = &self.buttons {
                buttons.draw(&mut body, overlay);
            }
        }
        body
    }
}

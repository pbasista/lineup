use serde_json::Value;

use super::{
    Ass, Canvas, HEIGHT, Language, PLAYLIST_FOOT, PLAYLIST_ROW, PLAYLIST_ROW_STEP, PLAYLIST_ROWS,
    PLAYLIST_TOP, PLAYLIST_WIDTH, Rect, Stroke, Theme, WIDTH, focus_index, osd, visible_range,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Resolution,
    FrameRate,
    Height(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Picker {
    canvas: Canvas,
    theme: Theme,
    start: usize,
    total: usize,
    focus: usize,
    selected: Option<usize>,
    rows: [Option<Row>; PLAYLIST_ROWS],
}

impl Picker {
    pub(super) fn new(tv: &Value, canvas: Canvas, theme: Theme) -> Option<Self> {
        if tv["interacting"] != true || tv["control"] != "video_quality" {
            return None;
        }
        let heights = tv["quality_heights"].as_array()?;
        let total = heights.len() + 2;
        let focus = focus_index(&tv["quality_focus"], total)?;
        let window = osd::list_window(
            total,
            PLAYLIST_ROWS,
            focus,
            osd::Scroll::Lead(PLAYLIST_ROWS / 2),
        );
        Some(Self {
            canvas,
            theme,
            start: window.start,
            total,
            focus,
            selected: focus_index(&tv["quality_selected"], total),
            rows: std::array::from_fn(|i| match window.start + i {
                0 => Some(Row::Resolution),
                1 => Some(Row::FrameRate),
                i if i < window.end => heights[i - 2].as_u64().map(Row::Height),
                _ => None,
            }),
        })
    }

    pub(super) fn draw(self, lang: Language) -> Ass {
        let mut ass = Ass::new(self.canvas);
        let p = self.theme.palette();
        let shown = self.total.min(PLAYLIST_ROWS);
        let h = PLAYLIST_TOP + shown as u32 * PLAYLIST_ROW_STEP + PLAYLIST_FOOT;
        let w = PLAYLIST_WIDTH;
        let x = (WIDTH - w) / 2;
        let y = (HEIGHT - h) / 2;
        let left = x + 22;
        let right = x + w - 22;
        let scrolling = self.total > shown;
        ass.rounded(Rect(x, y, w, h), osd::panel::linux(17.0), p.panel, 0);
        ass.fit_text(
            Rect(left, y + 14, w - if scrolling { 246 } else { 44 }, 48),
            36,
            lang.tr("Video quality"),
            p.text,
            0,
        );
        if scrolling {
            ass.right(
                Rect(right - 176, y + 22, 176, 30),
                21,
                &visible_range(lang, self.start, self.start + shown, self.total),
                p.muted,
                0,
            );
        }
        for (i, row) in self.rows.into_iter().enumerate() {
            let Some(row) = row else { continue };
            let absolute = self.start + i;
            let top = y + PLAYLIST_TOP + i as u32 * PLAYLIST_ROW_STEP;
            let focused = absolute == self.focus;
            ass.rounded_outline(
                Rect(x + 16, top, w - 32, PLAYLIST_ROW),
                11,
                if focused { p.accent_well } else { p.raised },
                0,
                focused.then_some(Stroke(3, p.text)),
            );
            if self.selected == Some(absolute) {
                ass.rounded(
                    Rect(x + 31, top + PLAYLIST_ROW / 2 - 5, 10, 10),
                    5,
                    p.accent,
                    0,
                );
            }
            let label = match row {
                Row::Resolution => format!("{} · {}", lang.tr("Auto"), lang.tr("Resolution")),
                Row::FrameRate => format!("{} · {}", lang.tr("Auto"), lang.tr("Frame rate")),
                Row::Height(height) => format!("{height}p"),
            };
            ass.fit_text(
                Rect(x + 55, top + PLAYLIST_ROW / 2 - 18, w - 77, 36),
                25,
                &label,
                p.text,
                0,
            );
        }
        ass.fit_text(
            Rect(left, y + h - 40, w / 3, 28),
            18,
            lang.tr("↑↓  Browse"),
            p.muted,
            0,
        );
        ass.fit_text(
            Rect(x + (w - 30) / 2, y + h - 40, 30, 28),
            18,
            lang.tr("OK"),
            p.accent,
            0,
        );
        ass.right(
            Rect(right - w / 3, y + h - 40, w / 3, 28),
            18,
            lang.tr("Back  Close"),
            p.muted,
            0,
        );
        ass
    }
}

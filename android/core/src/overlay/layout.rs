use crate::osd::{self, panel};

use super::state::IDLE_BUTTONS;

pub(super) const MARGIN: f32 = panel::INSET;
const CONTROL_LEFT: f32 = panel::INSET + panel::PADDING;
pub(super) const MAX_BUTTONS: usize = 15;
const CONTROL_DP: f32 = 42.0;
const SEEK_DP: f32 = 48.0;
const RAIL_HEIGHT: f32 = 4.5;
const MARK_X: [f32; 6] = [0.23, 0.78, 0.38, 0.68, 0.16, 0.57];
const MARK_Y: [f32; 6] = [0.27, 0.71, 0.75, 0.31, 0.53, 0.61];
pub(super) const MARK_COUNT: usize = MARK_X.len();
const GEOMETRY_LEN: usize = 39;
pub(super) const PROJECTION_LEN: usize = GEOMETRY_LEN + MAX_BUTTONS * 2;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Viewport {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub origin: f32,
    pub row: f32,
    pub stacked: bool,
    width_px: f32,
    seek_height_px: f32,
    min_control: f32,
    columns: usize,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 960.0,
            height: 540.0,
            scale: 1.0,
            origin: 0.0,
            row: panel::ROW,
            stacked: false,
            width_px: 960.0,
            seek_height_px: (SEEK_DP + RAIL_HEIGHT).ceil(),
            min_control: CONTROL_DP,
            columns: MAX_BUTTONS,
        }
    }
}

impl Viewport {
    pub fn resize(&mut self, w: i32, h: i32, density: f32) {
        if w == 0 || h == 0 {
            return;
        }
        let (w, h) = (w as f32, h as f32);
        let stacked = w < h * 0.95;
        let width = if stacked { 560.0 } else { 960.0 };
        let scale = (w / width).min(h / 540.0);
        let min_control = CONTROL_DP * density / scale;
        *self = Self {
            width,
            height: h / scale,
            scale,
            origin: (w - width * scale) / 2.0,
            row: min_control.clamp(panel::ROW, if stacked { 75.0 } else { 84.0 }),
            stacked,
            width_px: w,
            seek_height_px: (SEEK_DP * density + RAIL_HEIGHT * scale).ceil(),
            min_control,
            columns: (((width - 2.0 * CONTROL_LEFT) / min_control) as usize)
                .clamp(1, if stacked { 5 } else { MAX_BUTTONS }),
        };
    }

    fn content_width(self) -> f32 {
        self.width - 2.0 * CONTROL_LEFT
    }

    pub fn rail_height_px(self) -> f32 {
        RAIL_HEIGHT * self.scale
    }

    pub fn in_seek_strip(self, x: f32, y: f32) -> bool {
        (0.0..=self.width_px).contains(&x) && (0.0..self.seek_height_px).contains(&y)
    }

    pub fn seek_fraction(self, x: f32) -> f64 {
        // The first and last addressable screen pixels reach the endpoints.
        osd::progress_fraction(f64::from(x), f64::from((self.width_px - 1.0).max(1.0)))
    }

    pub fn list_rows(self) -> usize {
        (((self.height - 150.0) / (self.row + 4.0)) as usize).clamp(1, 8)
    }

    pub fn to_design(self, x: f32, y: f32) -> (f32, f32) {
        ((x - self.origin) / self.scale, y / self.scale)
    }

    pub fn mark_position(self, mark: Option<usize>) -> (f32, f32) {
        mark.map_or((0.0, 0.0), |i| {
            (self.width * MARK_X[i], self.height * MARK_Y[i])
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Layout {
    pub view: Viewport,
    pub buttons: usize,
    pub list_count: usize,
    pub scenes: usize,
    pub qr: bool,
    pub compact_video: bool,
}

impl Layout {
    pub fn button_rows(self) -> usize {
        self.buttons.div_ceil(self.view.columns).max(1)
    }

    pub fn panel_y(self) -> f32 {
        self.view.height - panel::BOTTOM - self.panel_height()
    }

    fn header_height(self) -> f32 {
        if self.compact_video {
            panel::VIDEO_ROW_TOP
        } else {
            panel::ROW_TOP
        }
    }

    fn panel_height(self) -> f32 {
        let foot = if self.compact_video {
            panel::VIDEO_FOOT
        } else {
            panel::FOOT
        };
        self.header_height() + self.button_rows() as f32 * self.view.row + foot
    }

    pub fn row_top(self) -> f32 {
        self.panel_y() + self.header_height()
    }

    fn action_width(self) -> f32 {
        if self.compact_video {
            panel::VIDEO_ACTION_WIDTH.min(self.view.content_width() * 0.22)
        } else {
            panel::LABEL_WIDTH
        }
    }

    fn clock_width(self) -> f32 {
        if self.compact_video {
            panel::VIDEO_CLOCK_WIDTH.min(self.view.content_width() * 0.21)
        } else {
            142.0
        }
    }

    pub fn button_width(self) -> f32 {
        panel::CELL
            .max(self.view.min_control)
            .min(self.view.content_width() / self.view.columns as f32)
    }

    pub fn row_x(self, row: usize) -> f32 {
        let columns = self.view.columns;
        let count = self.buttons.saturating_sub(row * columns).min(columns);
        osd::centered_start(self.view.width, count, self.button_width())
    }

    pub fn button_at(self, x: f32, y: f32) -> Option<usize> {
        let offset_y = y - self.row_top();
        if offset_y < 0.0 || offset_y >= self.button_rows() as f32 * self.view.row {
            return None;
        }
        let row = (offset_y / self.view.row) as usize;
        let offset_x = x - self.row_x(row);
        if offset_x < 0.0 {
            return None;
        }
        let columns = self.view.columns;
        let index = row * columns + (offset_x / self.button_width()) as usize;
        (index < self.buttons.min((row + 1) * columns)).then_some(index)
    }

    pub fn vertical_button(self, index: usize, up: bool) -> Option<usize> {
        let columns = self.view.columns;
        let row = index / columns;
        let adjacent = if up { row.checked_sub(1)? } else { row + 1 };
        let start = adjacent * columns;
        let last = self
            .buttons
            .saturating_sub(start)
            .min(columns)
            .checked_sub(1)?;
        let cell = self.button_width();
        let center = self.row_x(row) + (index % columns) as f32 * cell + cell / 2.0;
        let column = ((center - self.row_x(adjacent)) / cell) as usize;
        Some(start + column.min(last))
    }

    pub fn connection_height(self) -> f32 {
        if self.view.stacked && self.qr {
            388.0
        } else {
            284.0
        }
    }

    pub fn connection_y(self) -> f32 {
        ((self.view.height - self.connection_height() - self.view.row - 40.0) / 2.0).max(49.0)
    }

    pub fn idle_row_y(self) -> f32 {
        self.connection_y() + self.connection_height() + 12.0
    }

    pub fn idle_button_width(self) -> f32 {
        let count = IDLE_BUTTONS.len() as f32;
        (self.view.width - 2.0 * MARGIN - (count - 1.0) * 6.0) / count
    }

    pub fn visible_rows(self) -> usize {
        self.view.list_rows().min(self.list_count)
    }

    pub fn list_width(self) -> f32 {
        (self.view.width - 2.0 * MARGIN).min(690.0)
    }

    pub fn list_height(self) -> f32 {
        (self.visible_rows().max(1) + 1) as f32 * (self.view.row + 4.0) + 77.0
    }

    pub fn list_y(self) -> f32 {
        (self.view.height - self.list_height()) / 2.0
    }

    pub fn list_top(self) -> f32 {
        self.list_y() + 64.0
    }

    pub fn scene_x(self) -> f32 {
        if self.view.stacked {
            MARGIN
        } else {
            (self.view.width * 0.43).min(MARGIN + 386.0)
        }
    }

    pub fn scene_width(self) -> f32 {
        if self.scenes == 0 {
            return 0.0;
        }
        ((self.view.width - MARGIN - self.scene_x() - 8.0 * (self.scenes - 1) as f32)
            / self.scenes as f32)
            .min(154.0)
    }

    pub fn image_height(self) -> f32 {
        ((self.scene_width() - 8.0) * 9.0 / 16.0).min(74.0)
    }

    pub fn scene_y(self) -> f32 {
        self.panel_y() - self.image_height() - 35.0
    }

    pub fn projection(self) -> [f32; PROJECTION_LEN] {
        let view = self.view;
        let mut out = [0.0; PROJECTION_LEN];
        out[..GEOMETRY_LEN].copy_from_slice(&[
            view.width,
            view.height,
            view.scale,
            view.origin,
            view.row,
            f32::from(view.stacked as u8),
            self.panel_y(),
            CONTROL_LEFT,
            view.content_width(),
            self.button_width(),
            self.row_top(),
            self.button_rows() as f32,
            self.connection_y(),
            self.connection_height(),
            self.idle_row_y(),
            self.idle_button_width(),
            self.list_width(),
            self.list_height(),
            self.list_y(),
            self.list_top(),
            self.visible_rows() as f32,
            self.scene_x(),
            self.scene_y(),
            self.scene_width(),
            self.image_height(),
            panel::INSET,
            panel::RADIUS,
            f32::from(panel::OPACITY),
            panel::DIAMETER / 2.0,
            self.action_width(),
            self.panel_height(),
            view.rail_height_px(),
            if self.compact_video {
                panel::VIDEO_BASELINE
            } else {
                0.0
            },
            self.clock_width(),
            panel::VIDEO_TITLE_TOP,
            panel::VIDEO_TITLE_HEIGHT,
            panel::VIDEO_TITLE_SIZE,
            panel::VIDEO_TITLE_BASELINE,
            panel::VIDEO_TITLE_RADIUS,
        ]);
        let columns = view.columns;
        let cell = self.button_width();
        let row_top = self.row_top();
        for i in 0..self.buttons {
            let row = i / columns;
            out[GEOMETRY_LEN + i] = self.row_x(row) + (i % columns) as f32 * cell;
            out[GEOMETRY_LEN + MAX_BUTTONS + i] = row_top + row as f32 * view.row;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_wraps_on_phones_and_hits_the_projected_controls() {
        for (w, h, density, rows) in [
            (1080, 2400, 3.0, 3), // portrait phone
            (1920, 960, 3.0, 2),  // landscape phone
            (2560, 1600, 2.0, 1), // tablet
            (2560, 1080, 1.0, 1), // ultrawide
        ] {
            let mut view = Viewport::default();
            view.resize(w, h, density);
            let layout = Layout {
                view,
                buttons: 14,
                list_count: 0,
                scenes: 0,
                qr: false,
                compact_video: true,
            };
            assert_eq!(layout.button_rows(), rows);
            assert!(layout.button_width() * view.scale + 0.01 >= CONTROL_DP * density);
            let projected = layout.projection();
            let cell = layout.button_width();
            for index in 0..layout.buttons {
                let x = projected[GEOMETRY_LEN + index];
                let y = projected[GEOMETRY_LEN + MAX_BUTTONS + index];
                assert!(x + 0.01 >= CONTROL_LEFT && x + cell <= view.width - CONTROL_LEFT + 0.01);
                assert!(y + view.row < view.height - panel::BOTTOM);
                assert_eq!(
                    layout.button_at(x + cell / 2.0, y + view.row / 2.0),
                    Some(index)
                );
            }
        }
    }

    #[test]
    fn video_header_leaves_room_for_metadata_above_wrapped_transport() {
        for (w, h, density) in [(960, 540, 1.0), (1080, 2400, 3.0)] {
            let mut view = Viewport::default();
            view.resize(w, h, density);
            let video = Layout {
                view,
                buttons: 14,
                list_count: 0,
                scenes: 0,
                qr: false,
                compact_video: true,
            };
            let regular = Layout {
                compact_video: false,
                ..video
            };
            let projected = video.projection();
            let [
                panel_y,
                row_top,
                action_width,
                panel_height,
                baseline,
                clock_width,
            ] = [6, 10, 29, 30, 32, 33].map(|i| projected[i]);
            assert_eq!(regular.panel_height() - panel_height, 40.0);
            assert!(view.content_width() - action_width - clock_width > 240.0);
            assert!(panel_y + baseline + 10.0 < row_top);
            let bottom = row_top + video.button_rows() as f32 * view.row + panel::VIDEO_FOOT;
            assert!((bottom - (view.height - panel::BOTTOM)).abs() < 0.01);
        }
    }

    #[test]
    fn title_stays_between_the_rail_and_transport_with_wrapped_controls() {
        for (w, h, density) in [(960, 540, 1.0), (1080, 2400, 3.0), (1920, 960, 3.0)] {
            let mut view = Viewport::default();
            view.resize(w, h, density);
            let video = Layout {
                view,
                buttons: 14,
                list_count: 0,
                scenes: 0,
                qr: false,
                compact_video: true,
            };
            let projected = video.projection();
            let [panel_y, inset, rail_px, top, height, size, baseline] =
                [6, 25, 31, 34, 35, 36, 37].map(|i| projected[i]);
            assert!(top * view.scale > rail_px);
            assert!(
                view.in_seek_strip((view.origin + inset * view.scale).round(), top * view.scale)
            );
            assert!(top + height < panel_y);
            assert!(top + baseline + size * 0.25 <= top + height);
        }
    }

    #[test]
    fn vertical_focus_reaches_a_centered_partial_row_from_either_edge() {
        let mut view = Viewport::default();
        view.resize(1080, 2400, 3.0);
        let layout = Layout {
            view,
            buttons: 8,
            list_count: 0,
            scenes: 0,
            qr: false,
            compact_video: false,
        };
        assert_eq!(layout.vertical_button(0, false), Some(5));
        assert_eq!(layout.vertical_button(4, false), Some(7));
        assert_eq!(layout.vertical_button(7, false), None);
        assert_eq!(layout.vertical_button(6, true), Some(2));
    }
}

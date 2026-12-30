use crate::osd;

use super::state::IDLE_BUTTONS;

pub(super) const MARGIN: f32 = 30.0;
pub(super) const CONTROL_LEFT: f32 = MARGIN + 12.0;
pub(super) const MAX_BUTTONS: usize = 15;
const ROW: f32 = 54.0;
const MARK_X: [f32; 6] = [0.23, 0.78, 0.38, 0.68, 0.16, 0.57];
const MARK_Y: [f32; 6] = [0.27, 0.71, 0.75, 0.31, 0.53, 0.61];
pub(super) const MARK_COUNT: usize = MARK_X.len();
pub(super) const PROJECTION_LEN: usize = 26 + MAX_BUTTONS * 2;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Viewport {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub origin: f32,
    pub row: f32,
    pub stacked: bool,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 960.0,
            height: 540.0,
            scale: 1.0,
            origin: 0.0,
            row: ROW,
            stacked: false,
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
        *self = Self {
            width,
            height: h / scale,
            scale,
            origin: (w - width * scale) / 2.0,
            row: (42.0 * density / scale).clamp(ROW, if stacked { 75.0 } else { 84.0 }),
            stacked,
        };
    }

    pub fn columns(self) -> usize {
        if self.stacked { 5 } else { MAX_BUTTONS }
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
}

impl Layout {
    pub fn button_rows(self) -> usize {
        self.buttons.div_ceil(self.view.columns()).max(1)
    }

    pub fn panel_y(self) -> f32 {
        self.view.height - 153.0 - self.button_rows() as f32 * self.view.row
    }

    pub fn row_top(self) -> f32 {
        self.panel_y() + 98.0
    }

    pub fn track_width(self) -> f32 {
        self.view.width - 2.0 * CONTROL_LEFT
    }

    pub fn button_width(self) -> f32 {
        (self.view.row + 10.0).min(self.track_width() / self.view.columns() as f32)
    }

    pub fn row_x(self, row: usize) -> f32 {
        let columns = self.view.columns();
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
        let columns = self.view.columns();
        let index = row * columns + (offset_x / self.button_width()) as usize;
        (index < self.buttons.min((row + 1) * columns)).then_some(index)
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
        out[..26].copy_from_slice(&[
            view.width,
            view.height,
            view.scale,
            view.origin,
            view.row,
            f32::from(view.stacked as u8),
            self.panel_y(),
            CONTROL_LEFT,
            self.track_width(),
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
            (self.track_width() * view.scale).round().max(1.0),
        ]);
        for i in 0..self.buttons {
            let row = i / view.columns();
            out[26 + i] = self.row_x(row) + (i % view.columns()) as f32 * self.button_width();
            out[26 + MAX_BUTTONS + i] = self.row_top() + row as f32 * view.row;
        }
        out
    }
}

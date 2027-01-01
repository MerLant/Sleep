//! Where the shapes of a plugin's canvas are in the window.

use gpui::{Bounds, Pixels, Point, point, px};

/// How a canvas lies in the window: its shapes keep their proportions.
#[derive(Clone, Copy)]
pub struct Scale {
    origin: Point<Pixels>,
    pub factor: f32,
}

impl Scale {
    pub fn new(bounds: Bounds<Pixels>, (width, height): (f32, f32)) -> Self {
        let room = [f32::from(bounds.size.width), f32::from(bounds.size.height)];
        let factor = (room[0] / width.max(1.0)).min(room[1] / height.max(1.0));
        let shift = point(px((room[0] - width * factor) / 2.0), px((room[1] - height * factor) / 2.0));
        Self { origin: bounds.origin + shift, factor }
    }

    /// From the canvas to the window.
    pub fn there(self, x: f32, y: f32) -> Point<Pixels> {
        self.origin + point(px(x * self.factor), px(y * self.factor))
    }

    /// From the window to the canvas.
    pub fn back(self, at: Point<Pixels>) -> (f32, f32) {
        let from = at - self.origin;
        // Nothing can be pointed at in a canvas without a size.
        let factor = self.factor.max(f32::EPSILON);
        (f32::from(from.x) / factor, f32::from(from.y) / factor)
    }
}

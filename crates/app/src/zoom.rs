//! Digital zoom of the single-camera view: which part of the picture is shown.
//!
//! Positions are fractions of the picture (0..1 across and down). The shown part keeps the
//! picture's shape and always stays inside it.

/// Most zoom: beyond this a camera's picture is only blocks.
pub const MAX: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zoom {
    /// 1 = whole picture.
    pub scale: f32,
    /// Centre of the shown part.
    pub center: [f32; 2],
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            scale: 1.0,
            center: [0.5, 0.5],
        }
    }
}

impl Zoom {
    pub fn is_zoomed(&self) -> bool {
        self.scale > 1.001
    }

    /// The shown part as [x, y, width, height] (what the renderer takes).
    pub fn view(&self) -> [f32; 4] {
        let w = 1.0 / self.scale;
        [self.center[0] - w / 2.0, self.center[1] - w / 2.0, w, w]
    }

    /// Keep the shown part inside the picture.
    fn clamp(&mut self) {
        self.scale = self.scale.clamp(1.0, MAX);
        let half = 0.5 / self.scale;
        for c in &mut self.center {
            *c = c.clamp(half, 1.0 - half);
        }
    }

    /// Zoom by `factor` keeping the point under the pointer still; `at` is the pointer as
    /// a fraction of the shown area.
    pub fn zoom_at(&mut self, factor: f32, at: [f32; 2]) {
        let [x0, y0, w, _] = self.view();
        let target = [x0 + at[0] * w, y0 + at[1] * w];
        self.scale *= factor;
        self.clamp();
        let w = 1.0 / self.scale;
        self.center = [
            target[0] - at[0] * w + w / 2.0,
            target[1] - at[1] * w + w / 2.0,
        ];
        self.clamp();
    }

    /// Drag the picture by `delta`, a fraction of the shown area (the picture follows the
    /// pointer).
    pub fn pan(&mut self, delta: [f32; 2]) {
        let w = 1.0 / self.scale;
        self.center[0] -= delta[0] * w;
        self.center[1] -= delta[1] * w;
        self.clamp();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
    }

    #[test]
    fn starts_with_the_whole_picture() {
        let z = Zoom::default();
        assert!(!z.is_zoomed());
        assert_eq!(z.view(), [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer() {
        let mut z = Zoom::default();
        // Zoom 2x on the top-left quarter point.
        z.zoom_at(2.0, [0.25, 0.25]);
        let [x, y, w, _] = z.view();
        assert!((w - 0.5).abs() < 1e-5);
        // That picture point (0.25, 0.25) is still a quarter of the way across the view.
        assert!((x + 0.25 * w - 0.25).abs() < 1e-5 && (y + 0.25 * w - 0.25).abs() < 1e-5);
    }

    #[test]
    fn never_shows_outside_the_picture() {
        let mut z = Zoom::default();
        // Zooming on a corner can't push the view past the edge.
        z.zoom_at(4.0, [1.0, 1.0]);
        let [x, y, w, h] = z.view();
        assert!(x >= 0.0 && y >= 0.0 && x + w <= 1.0 + 1e-6 && y + h <= 1.0 + 1e-6);
        assert!(close(z.view(), [0.75, 0.75, 0.25, 0.25]));
        // Nor can a pan.
        z.pan([5.0, -5.0]);
        assert!(close(z.view(), [0.0, 0.75, 0.25, 0.25]));
    }

    #[test]
    fn zoom_is_limited_both_ways() {
        let mut z = Zoom::default();
        z.zoom_at(0.5, [0.5, 0.5]);
        assert_eq!(z.scale, 1.0);
        z.zoom_at(100.0, [0.5, 0.5]);
        assert_eq!(z.scale, MAX);
        // Back out completely: whole picture again, wherever it was panned to.
        z.pan([0.3, 0.3]);
        z.zoom_at(0.01, [0.2, 0.9]);
        assert_eq!(z.view(), [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn pan_follows_the_pointer() {
        let mut z = Zoom::default();
        z.zoom_at(2.0, [0.5, 0.5]);
        // Dragging right by a quarter of the view moves the picture right: we see more
        // of its left side.
        z.pan([0.25, 0.0]);
        assert!(close(z.view(), [0.125, 0.25, 0.5, 0.5]));
    }
}

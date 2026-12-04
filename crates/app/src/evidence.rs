//! What a check saw, kept for the user: the picture a check's boxes are drawn on.
//!
//! Only [`Picture`] and [`picture_of`] exist so far; the store and the drawing helpers come
//! with the slices that show the evidence.

use video::Frame;

use crate::snapshot::to_rgb;

/// Widest picture kept per check. About 1.7 MB as RGB, plenty for a thumbnail and an
/// enlarged view.
pub const PICTURE_MAX_W: u32 = 800;

/// A small RGB copy of a frame, cheap to keep and to hand to the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// `width * height * 3` bytes.
    pub rgb: Vec<u8>,
}

/// `f` as RGB, shrunk to at most `max_w` wide with its aspect kept (never enlarged).
///
/// Colours come from [`to_rgb`], so a picture matches a saved snapshot. Shrinking picks the
/// nearest source pixel: fast, and these pictures only carry boxes for the eye.
pub fn picture_of(f: &Frame, max_w: u32) -> Picture {
    let full = to_rgb(f);
    if f.width <= max_w || f.width == 0 || f.height == 0 {
        return Picture {
            width: f.width,
            height: f.height,
            rgb: full,
        };
    }
    let w = max_w.max(1);
    let h = ((u64::from(f.height) * u64::from(w)) / u64::from(f.width)).max(1) as u32;
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        let sy = (u64::from(y) * u64::from(f.height) / u64::from(h)) as usize;
        for x in 0..w {
            let sx = (u64::from(x) * u64::from(f.width) / u64::from(w)) as usize;
            let at = (sy * f.width as usize + sx) * 3;
            rgb.extend_from_slice(&full[at..at + 3]);
        }
    }
    Picture {
        width: w,
        height: h,
        rgb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w` x `h` frame with a luma ramp, so pixels differ.
    fn frame(w: u32, h: u32) -> Frame {
        Frame {
            width: w,
            height: h,
            y: (0..w * h).map(|i| (i * 7 % 200) as u8 + 20).collect(),
            uv: vec![128; (w.div_ceil(2) * h.div_ceil(2) * 2) as usize],
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        }
    }

    #[test]
    fn small_frames_match_the_snapshot_colours() {
        let f = frame(4, 4);
        let p = picture_of(&f, 4);
        assert_eq!((p.width, p.height), (4, 4));
        assert_eq!(p.rgb, to_rgb(&f));
        assert_eq!(picture_of(&f, 800), p, "never enlarged");
    }

    #[test]
    fn wide_frames_shrink_keeping_the_aspect() {
        let f = frame(1600, 900);
        let p = picture_of(&f, PICTURE_MAX_W);
        assert_eq!((p.width, p.height), (800, 450));
        assert_eq!(p.rgb.len(), 800 * 450 * 3);
        // Top-left pixel is the source's top-left pixel.
        assert_eq!(p.rgb[..3], to_rgb(&f)[..3]);
    }

    #[test]
    fn odd_shapes_stay_within_bounds() {
        let p = picture_of(&frame(1001, 7), 800);
        assert_eq!(p.width, 800);
        assert_eq!(p.rgb.len(), (p.width * p.height * 3) as usize);
        assert!(p.height >= 1);
    }
}

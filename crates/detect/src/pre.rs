//! Frame -> network input: colour conversion, letterbox resize, BGR planar f32.
//!
//! YOLOX expects BGR, 0..255 (no mean/std), NCHW, with the picture placed at the top-left of a
//! square canvas padded with 114. Boxes come back in canvas pixels and are divided by
//! [`Letterbox::scale`] to get frame pixels (the offset is zero because of top-left placement).

use std::borrow::Cow;

use crate::DetectError;
use crate::moving::Luma;

/// Canvas padding value used by YOLOX training.
const PAD: f32 = 114.0;

/// A camera frame, borrowed from the decoder. Both layouts are tightly validated on use.
#[derive(Debug, Clone, Copy)]
pub enum Image<'a> {
    /// Packed 8-bit RGB, `width * height * 3` bytes, no row padding.
    Rgb {
        width: u32,
        height: u32,
        data: &'a [u8],
    },
    /// 8-bit 4:2:0 with a full-size Y plane and an interleaved half-size UV plane
    /// (what the video decoder produces). Strides are in bytes.
    Nv12 {
        width: u32,
        height: u32,
        y: &'a [u8],
        y_stride: usize,
        uv: &'a [u8],
        uv_stride: usize,
    },
}

impl<'a> Image<'a> {
    pub fn width(&self) -> u32 {
        match self {
            Self::Rgb { width, .. } | Self::Nv12 { width, .. } => *width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Rgb { height, .. } | Self::Nv12 { height, .. } => *height,
        }
    }

    /// The brightness plane, used by the moving filter. Borrowed for NV12, computed for RGB.
    ///
    /// # Errors
    /// [`DetectError::BadImage`] if the buffers don't match the declared size.
    pub fn luma(&self) -> Result<Luma<'_>, DetectError> {
        self.validate()?;
        let (w, h) = (self.width() as usize, self.height() as usize);
        Ok(match self {
            Self::Nv12 { y, y_stride, .. } => {
                Luma::new(self.width(), self.height(), *y_stride, Cow::Borrowed(*y))
            }
            Self::Rgb { data, .. } => {
                let plane = (0..w * h)
                    .map(|i| {
                        let p = &data[i * 3..i * 3 + 3];
                        ((299 * u32::from(p[0]) + 587 * u32::from(p[1]) + 114 * u32::from(p[2]))
                            / 1000) as u8
                    })
                    .collect();
                Luma::new(self.width(), self.height(), w, Cow::Owned(plane))
            }
        })
    }

    fn validate(&self) -> Result<(), DetectError> {
        let (w, h) = (self.width() as usize, self.height() as usize);
        if w == 0 || h == 0 {
            return Err(DetectError::BadImage("zero size".into()));
        }
        let ok = match self {
            Self::Rgb { data, .. } => data.len() == w * h * 3,
            Self::Nv12 {
                y,
                y_stride,
                uv,
                uv_stride,
                ..
            } => {
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                *y_stride >= w
                    && *uv_stride >= cw * 2
                    && y.len() >= (h - 1) * y_stride + w
                    && uv.len() >= (ch - 1) * uv_stride + cw * 2
            }
        };
        if ok {
            Ok(())
        } else {
            Err(DetectError::BadImage(
                "buffer is smaller than the declared size".into(),
            ))
        }
    }

    /// Packed RGB of the region `[x0, y0, x1, y1]` (right and bottom edges exclusive) at native
    /// resolution, with its width and height. Only the region is converted, so cropping a
    /// 4K frame is cheap. Works for odd offsets in NV12: the chroma sample of a pixel is the
    /// one covering it in the whole frame.
    ///
    /// # Errors
    /// [`DetectError::BadImage`] if the buffers don't match the declared size, or the region
    /// is empty or reaches outside the image.
    pub fn crop_rgb(&self, region: [u32; 4]) -> Result<(Vec<u8>, u32, u32), DetectError> {
        self.validate()?;
        let [x0, y0, x1, y1] = region;
        if x1 <= x0 || y1 <= y0 || x1 > self.width() || y1 > self.height() {
            return Err(DetectError::BadImage(format!(
                "crop {region:?} is empty or outside the {}x{} image",
                self.width(),
                self.height()
            )));
        }
        let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let mut out = Vec::with_capacity(w * h * 3);
        match *self {
            Self::Rgb { width, data, .. } => {
                for row in y0 as usize..y1 as usize {
                    let start = (row * width as usize + x0 as usize) * 3;
                    out.extend_from_slice(&data[start..start + w * 3]);
                }
            }
            Self::Nv12 {
                y,
                y_stride,
                uv,
                uv_stride,
                ..
            } => {
                for row in y0 as usize..y1 as usize {
                    for col in x0 as usize..x1 as usize {
                        let c = (row / 2) * uv_stride + (col / 2) * 2;
                        out.extend_from_slice(&yuv_to_rgb(
                            y[row * y_stride + col],
                            uv[c],
                            uv[c + 1],
                        ));
                    }
                }
            }
        }
        Ok((out, w as u32, h as u32))
    }

    /// Packed RGB at native size (borrowed when already RGB).
    fn to_rgb(self) -> Cow<'a, [u8]> {
        match self {
            Self::Rgb { data, .. } => Cow::Borrowed(data),
            Self::Nv12 {
                width,
                height,
                y,
                y_stride,
                uv,
                uv_stride,
            } => {
                let (w, h) = (width as usize, height as usize);
                let mut out = Vec::with_capacity(w * h * 3);
                for row in 0..h {
                    for col in 0..w {
                        let yy = y[row * y_stride + col];
                        let c = (row / 2) * uv_stride + (col / 2) * 2;
                        out.extend_from_slice(&yuv_to_rgb(yy, uv[c], uv[c + 1]));
                    }
                }
                Cow::Owned(out)
            }
        }
    }
}

/// Limited-range BT.601 YUV -> RGB. 601 (not 709) because the app's own display path goes
/// through swscale, which assumes it when the stream doesn't say; the small hue difference
/// doesn't matter to a detector.
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let c = 1.164 * (f32::from(y) - 16.0);
    let (d, e) = (f32::from(u) - 128.0, f32::from(v) - 128.0);
    let q = |x: f32| x.round().clamp(0.0, 255.0) as u8;
    [
        q(c + 1.596 * e),
        q(c - 0.392 * d - 0.813 * e),
        q(c + 2.017 * d),
    ]
}

/// A letterboxed network input.
#[derive(Debug, Clone, PartialEq)]
pub struct Letterbox {
    /// `3 * size * size` floats: B plane, G plane, R plane, 0..255, padding 114.
    pub data: Vec<f32>,
    /// Frame pixels -> canvas pixels. Divide model boxes by this to get frame pixels.
    pub scale: f32,
}

/// Resizes `image` to fit a `size` x `size` canvas, keeping aspect ratio, placed at the
/// top-left; the rest is padded with 114.
///
/// Bilinear alone aliases when shrinking by 2x or more (a 2560x1440 main stream into 640),
/// which measurably lowers scores on fine texture (a night animal went from 0.62 to 0.50), so
/// large reductions first average whole `k` x `k` blocks (see [`box_reduce`]) and bilinear
/// does the remainder.
///
/// # Errors
/// [`DetectError::BadImage`] if the buffers don't match the declared size.
pub fn letterbox(image: &Image, size: u32) -> Result<Letterbox, DetectError> {
    image.validate()?;
    let (sw, sh) = (image.width() as usize, image.height() as usize);
    let s = size as usize;
    let scale = (size as f32 / sw as f32).min(size as f32 / sh as f32);
    let dw = ((sw as f32 * scale) as usize).clamp(1, s);
    let dh = ((sh as f32 * scale) as usize).clamp(1, s);
    let full = (*image).to_rgb();
    let k = (1.0 / scale).floor() as usize;
    let reduced;
    let (rgb, rw, rh, step) = if k >= 2 {
        reduced = box_reduce(&full, sw, sh, k);
        (&reduced.0[..], reduced.1, reduced.2, scale * k as f32)
    } else {
        (&full[..], sw, sh, scale)
    };
    let n = s * s;
    let mut data = vec![PAD; 3 * n];
    for dy in 0..dh {
        let (y0, y1, fy) = taps(dy, step, rh);
        for dx in 0..dw {
            let (x0, x1, fx) = taps(dx, step, rw);
            let at = |x: usize, y: usize, c: usize| f32::from(rgb[(y * rw + x) * 3 + c]);
            for c in 0..3 {
                let top = at(x0, y0, c) * (1.0 - fx) + at(x1, y0, c) * fx;
                let bot = at(x0, y1, c) * (1.0 - fx) + at(x1, y1, c) * fx;
                // Output planes are B, G, R; `c` indexes R, G, B.
                data[(2 - c) * n + dy * s + dx] = top * (1.0 - fy) + bot * fy;
            }
        }
    }
    Ok(Letterbox { data, scale })
}

/// Averages `k` x `k` pixel blocks of a packed RGB image; edge blocks average what exists.
/// Returns the reduced pixels and their width and height (`ceil(dim / k)`), so reduced pixel
/// `j` covers source pixels `j * k .. (j + 1) * k` and coordinates scale by exactly `k`.
fn box_reduce(rgb: &[u8], w: usize, h: usize, k: usize) -> (Vec<u8>, usize, usize) {
    let (rw, rh) = (w.div_ceil(k), h.div_ceil(k));
    let mut out = Vec::with_capacity(rw * rh * 3);
    let mut sums = vec![0u32; rw * 3];
    for ry in 0..rh {
        sums.fill(0);
        let rows = ry * k..((ry + 1) * k).min(h);
        for y in rows.clone() {
            let row = rgb[y * w * 3..(y + 1) * w * 3].as_chunks::<3>().0;
            for (x, px) in row.iter().enumerate() {
                let acc = &mut sums[x / k * 3..x / k * 3 + 3];
                for c in 0..3 {
                    acc[c] += u32::from(px[c]);
                }
            }
        }
        for rx in 0..rw {
            let cols = ((rx + 1) * k).min(w) - rx * k;
            let count = (rows.len() * cols) as u32;
            for c in 0..3 {
                out.push(((sums[rx * 3 + c] + count / 2) / count) as u8);
            }
        }
    }
    (out, rw, rh)
}

/// The two source samples and the blend weight for destination pixel `d`.
fn taps(d: usize, scale: f32, len: usize) -> (usize, usize, f32) {
    let src = ((d as f32 + 0.5) / scale - 0.5).clamp(0.0, (len - 1) as f32);
    let lo = src.floor() as usize;
    (lo, (lo + 1).min(len - 1), src - lo as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2x2 NV12, every pixel red in BT.601 limited range (Y 81, U 90, V 240).
    fn red_nv12() -> Image<'static> {
        Image::Nv12 {
            width: 2,
            height: 2,
            y: &[81; 4],
            y_stride: 2,
            uv: &[90, 240],
            uv_stride: 2,
        }
    }

    fn plane(lb: &Letterbox, size: usize, p: usize, x: usize, y: usize) -> f32 {
        lb.data[p * size * size + y * size + x]
    }

    #[test]
    fn nv12_red_becomes_bgr_planes() {
        let lb = letterbox(&red_nv12(), 4).unwrap();
        assert_eq!(lb.scale, 2.0);
        // B, G, R planes at the centre pixel.
        assert!(plane(&lb, 4, 0, 1, 1) <= 1.0);
        assert!(plane(&lb, 4, 1, 1, 1) <= 1.0);
        assert!(plane(&lb, 4, 2, 1, 1) >= 254.0);
    }

    #[test]
    fn letterbox_pads_below_with_114_and_scales_back() {
        // 2x1 image in a 4x4 canvas: scale 2, picture 4x2 at the top, rows 2..4 are padding.
        let img = Image::Rgb {
            width: 2,
            height: 1,
            data: &[10, 20, 30, 10, 20, 30],
        };
        let lb = letterbox(&img, 4).unwrap();
        assert_eq!(lb.scale, 2.0);
        assert_eq!(plane(&lb, 4, 0, 0, 0), 30.0); // B
        assert_eq!(plane(&lb, 4, 1, 3, 1), 20.0); // G
        assert_eq!(plane(&lb, 4, 2, 2, 0), 10.0); // R
        for p in 0..3 {
            assert_eq!(plane(&lb, 4, p, 0, 2), 114.0);
            assert_eq!(plane(&lb, 4, p, 3, 3), 114.0);
        }
        // Canvas corner (4, 2) is frame corner (2, 1).
        assert_eq!([4.0 / lb.scale, 2.0 / lb.scale], [2.0, 1.0]);
    }

    /// A 6x4 NV12 picture with a different Y per pixel and different chroma per 2x2 block.
    fn gradient_nv12() -> (Vec<u8>, Vec<u8>) {
        let y: Vec<u8> = (0..24).map(|i| 40 + i as u8 * 8).collect();
        let uv: Vec<u8> = (0..6)
            .flat_map(|b| [60 + b as u8 * 20, 200 - b as u8 * 20])
            .collect();
        (y, uv)
    }

    #[test]
    fn rgb_crop_copies_the_region() {
        // 3x2 picture, pixel value = its index.
        let data: Vec<u8> = (0..18).collect();
        let img = Image::Rgb {
            width: 3,
            height: 2,
            data: &data,
        };
        let (rgb, w, h) = img.crop_rgb([1, 0, 3, 2]).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgb, [3, 4, 5, 6, 7, 8, 12, 13, 14, 15, 16, 17]);
    }

    #[test]
    fn nv12_crop_matches_the_same_region_of_the_whole_picture() {
        let (y, uv) = gradient_nv12();
        let img = Image::Nv12 {
            width: 6,
            height: 4,
            y: &y,
            y_stride: 6,
            uv: &uv,
            uv_stride: 6,
        };
        let full = img.to_rgb();
        // Odd offsets cut through chroma blocks; the whole frame's chroma must still apply.
        for region in [[1, 1, 5, 3], [0, 0, 6, 4], [5, 3, 6, 4], [3, 0, 4, 4]] {
            let (rgb, w, h) = img.crop_rgb(region).unwrap();
            let mut want = Vec::new();
            for row in region[1]..region[3] {
                let start = (row * 6 + region[0]) as usize * 3;
                want.extend_from_slice(&full[start..start + (region[2] - region[0]) as usize * 3]);
            }
            assert_eq!((w, h), (region[2] - region[0], region[3] - region[1]));
            assert_eq!(rgb, want, "{region:?}");
        }
    }

    #[test]
    fn a_bad_crop_is_an_error() {
        let img = red_nv12();
        for region in [[1, 1, 1, 2], [0, 0, 3, 2], [2, 0, 1, 2], [0, 0, 2, 5]] {
            assert!(
                matches!(img.crop_rgb(region), Err(DetectError::BadImage(_))),
                "{region:?}"
            );
        }
    }

    #[test]
    fn downscale_blends_neighbours() {
        let img = Image::Rgb {
            width: 2,
            height: 2,
            data: &[0, 0, 0, 100, 100, 100, 0, 0, 0, 100, 100, 100],
        };
        let lb = letterbox(&img, 1).unwrap();
        assert_eq!(lb.data[0], 50.0);
    }

    #[test]
    fn box_reduce_averages_blocks_and_partial_edges() {
        // 3x2 grey values reduced by 2: one full 2x2 block and a 1x2 edge block.
        let img: Vec<u8> = [0, 10, 100, 20, 30, 200]
            .into_iter()
            .flat_map(|v| [v, v, v])
            .collect();
        let (out, w, h) = box_reduce(&img, 3, 2, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(out, [15, 15, 15, 150, 150, 150]);
    }

    #[test]
    fn large_downscale_averages_instead_of_aliasing() {
        // 8x8 checkerboard of 0/200 into a 2x2 canvas: bilinear alone would pick single
        // pixels (0 or 200); the block average gives 100 everywhere.
        let data: Vec<u8> = (0..64)
            .flat_map(|i| {
                let v = if (i % 8 + i / 8) % 2 == 0 { 0 } else { 200 };
                [v, v, v]
            })
            .collect();
        let img = Image::Rgb {
            width: 8,
            height: 8,
            data: &data,
        };
        let lb = letterbox(&img, 2).unwrap();
        assert_eq!(lb.scale, 0.25);
        assert!(lb.data[..4].iter().all(|&v| (v - 100.0).abs() < 1.0));
    }

    #[test]
    fn rejects_short_or_empty_buffers() {
        let short = Image::Rgb {
            width: 2,
            height: 2,
            data: &[0; 11],
        };
        assert!(matches!(
            letterbox(&short, 4),
            Err(DetectError::BadImage(_))
        ));
        let empty = Image::Rgb {
            width: 0,
            height: 2,
            data: &[],
        };
        assert!(matches!(
            letterbox(&empty, 4),
            Err(DetectError::BadImage(_))
        ));
        let nv = Image::Nv12 {
            width: 2,
            height: 2,
            y: &[0; 4],
            y_stride: 2,
            uv: &[0],
            uv_stride: 2,
        };
        assert!(matches!(letterbox(&nv, 4), Err(DetectError::BadImage(_))));
    }

    #[test]
    fn luma_of_nv12_is_the_y_plane_and_rgb_is_weighted() {
        let nv = red_nv12();
        assert_eq!(nv.luma().unwrap().row(1), &[81, 81]);
        let rgb = Image::Rgb {
            width: 1,
            height: 1,
            data: &[255, 0, 0],
        };
        assert_eq!(rgb.luma().unwrap().row(0), &[76]);
    }
}

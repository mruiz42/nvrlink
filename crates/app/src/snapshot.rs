//! Snapshots: the camera's current picture, at full resolution, saved as a PNG in the
//! Pictures folder (`Pictures/nvrlink/<camera> <date> <time>.png`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use video::Frame;

use crate::clock::{Day, hms};
use crate::render::color_rows;

/// RGB bytes of a decoded NV12 frame (same colour maths as the renderer).
pub fn to_rgb(f: &Frame) -> Vec<u8> {
    let rows = color_rows(f.color, f.full_range);
    let (w, h) = (f.width as usize, f.height as usize);
    let cw = f.chroma_width() as usize;
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let luma = f32::from(f.y[y * w + x]) / 255.0;
            let c = ((y / 2) * cw + x / 2) * 2;
            let (cb, cr) = (f32::from(f.uv[c]) / 255.0, f32::from(f.uv[c + 1]) / 255.0);
            for r in rows {
                let v = r[0] * luma + r[1] * cb + r[2] * cr + r[3];
                out.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        }
    }
    out
}

/// The user's Pictures folder (falls back to the home folder, then the current one).
pub fn pictures_dir() -> PathBuf {
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    // Linux desktops can move it (user-dirs.dirs); honour the variable if it is set.
    if let Some(p) = std::env::var_os("XDG_PICTURES_DIR").map(PathBuf::from)
        && p.is_absolute()
    {
        return p;
    }
    match home {
        Some(h) if h.join("Pictures").is_dir() => h.join("Pictures"),
        Some(h) => h,
        None => PathBuf::from("."),
    }
}

/// "Front Door 2026-12-01 04-31-33.png": the camera's name (minus characters file
/// systems refuse) and a device-local time.
pub fn file_name(camera: &str, local_secs: i64) -> String {
    let name: String = camera
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim().trim_matches('.');
    let name = if name.is_empty() { "camera" } else { name };
    let d = Day::from_local(local_secs);
    format!(
        "{name} {}-{:02}-{:02} {}.png",
        d.year,
        d.month,
        d.day,
        hms(local_secs).replace(':', "-")
    )
}

/// Write `frame` to `path` as a PNG, creating the folder if needed.
pub fn save(frame: &Frame, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file =
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().context("writing the PNG")?;
    w.write_image_data(&to_rgb(frame))
        .context("writing the PNG")?;
    w.finish().context("writing the PNG")?;
    Ok(())
}

/// A path in `dir` for `name` that doesn't exist yet ("… (2).png" when it does).
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let ext = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("some number is free")
}

/// Show `path` in the system's file browser.
pub fn reveal(path: &Path) {
    let r = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
    } else if cfg!(windows) {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()
    } else {
        let dir = path.parent().unwrap_or(Path::new("."));
        std::process::Command::new("xdg-open").arg(dir).spawn()
    };
    if let Err(e) = r {
        log::warn!("could not open the file browser: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use video::ColorSpace;

    fn frame(y: u8, cb: u8, cr: u8) -> Frame {
        Frame {
            width: 4,
            height: 2,
            y: vec![y; 8],
            uv: [cb, cr].repeat(2),
            color: ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        }
    }

    #[test]
    fn grey_and_red_come_out_right() {
        let grey = to_rgb(&frame(126, 128, 128));
        assert_eq!(grey.len(), 4 * 2 * 3);
        assert!(grey.iter().all(|&v| (127..=129).contains(&v)), "{grey:?}");
        // Limited-range BT.709 red: Y 63, Cb 102, Cr 240.
        let red = to_rgb(&frame(63, 102, 240));
        assert!(
            red[0] > 245 && red[1] < 10 && red[2] < 10,
            "{:?}",
            &red[..3]
        );
    }

    #[test]
    fn file_names_are_safe() {
        // 2026-12-01 04:31:33 local.
        let t = crate::clock::days_from_civil(2026, 12, 1) * 86_400 + 4 * 3600 + 31 * 60 + 33;
        assert_eq!(
            file_name("Front Door", t),
            "Front Door 2026-12-01 04-31-33.png"
        );
        assert_eq!(file_name("a/b:c", t), "a_b_c 2026-12-01 04-31-33.png");
        assert_eq!(file_name(" .. ", t), "camera 2026-12-01 04-31-33.png");
    }

    #[test]
    fn saves_a_png_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("nvrlink-snap-{}", std::process::id()));
        let p = unique_path(&dir, "x.png");
        save(&frame(126, 128, 128), &p).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(unique_path(&dir, "x.png"), dir.join("x (2).png"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

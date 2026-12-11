//! Showing a check's evidence: boxes painted over a picture or a video tile, alert
//! thumbnails, the enlarged "Detection" window with its box list and Save PNG.
//!
//! The pictures come from [`crate::evidence`]; this file only draws them, so none of it is
//! needed headless.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, ColorImage, Context, FontId, Rect, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Ui, pos2, vec2,
};

use crate::evidence::{Evidence, Picture, draw_boxes, label_color, shrink, to_screen};

/// Thumbnails of alerts are this big (pixels, 16:9).
pub const THUMB_W: f32 = 96.0;
pub const THUMB_H: f32 = 54.0;
/// The enlarged picture is shown at most this wide.
const DETAIL_MAX_W: f32 = 800.0;

/// A picture as a GPU texture.
pub fn texture_of(ctx: &Context, name: &str, p: &Picture) -> TextureHandle {
    let image = ColorImage::from_rgb([p.width as usize, p.height as usize], &p.rgb);
    ctx.load_texture(name, image, TextureOptions::LINEAR)
}

/// A thumbnail-sized texture of `p`.
pub fn thumbnail_of(ctx: &Context, name: &str, p: &Picture) -> TextureHandle {
    texture_of(ctx, name, &shrink(p, THUMB_W as u32 * 2))
}

/// The largest rectangle of `aspect` (width / height) centred in `outer`.
pub fn fit_rect(outer: Rect, aspect: f32) -> Rect {
    let size = if outer.width() / outer.height() > aspect {
        vec2(outer.height() * aspect, outer.height())
    } else {
        vec2(outer.width(), outer.width() / aspect)
    };
    Rect::from_center_size(outer.center(), size)
}

/// "Person 0.78", or "low score 0.41" for a box that didn't count.
pub fn box_label(b: &detect::BoxEvidence) -> String {
    if b.reason == detect::Reason::Kept {
        format!("{} {:.2}", label_name(b.label), b.score)
    } else {
        format!("{} {:.2}", detect::report::reason_text(b.reason), b.score)
    }
}

/// The kind a detector label counts as, in words.
pub fn label_name(l: detect::Label) -> &'static str {
    match l {
        detect::Label::Person => "Person",
        detect::Label::Vehicle => "Vehicle",
        detect::Label::Animal => "Animal",
    }
}

/// Paints the boxes of `ev`'s best frame on the video rectangle `video` under zoom `view`:
/// kept ones solid in their kind's colour, rejected ones grey and dashed. `alpha` (0..=1)
/// fades them; `labels` writes each box's text above it (below its top edge when there is
/// no room above), always inside `video`. A label that would overlap one already placed is
/// left out: kept boxes are labelled first, then the rest, and the box list has them all.
pub fn paint_boxes(
    painter: &egui::Painter,
    ev: &Evidence,
    video: Rect,
    view: [f32; 4],
    alpha: f32,
    labels: bool,
) {
    let best = ev.report.best_frame;
    let mut boxes: Vec<&detect::BoxEvidence> =
        ev.report.boxes.iter().filter(|b| b.frame == best).collect();
    // Kept first (so their labels win), the surest first.
    boxes.sort_by(|a, b| {
        let kept = |x: &detect::BoxEvidence| x.reason != detect::Reason::Kept;
        kept(a).cmp(&kept(b)).then(b.score.total_cmp(&a.score))
    });
    let mut placed: Vec<Rect> = Vec::new();
    for b in boxes {
        let Some(r) = to_screen(b.bbox, video, view) else {
            continue;
        };
        let kept = b.reason == detect::Reason::Kept;
        let color = if kept {
            label_color(b.label)
        } else {
            Color32::from_gray(170)
        }
        .gamma_multiply(alpha);
        if kept {
            painter.rect_stroke(r, 0.0, Stroke::new(2.0, color), StrokeKind::Outside);
        } else {
            let corners = [
                r.left_top(),
                r.right_top(),
                r.right_bottom(),
                r.left_bottom(),
                r.left_top(),
            ];
            painter.extend(egui::Shape::dashed_line(
                &corners,
                Stroke::new(1.0, color),
                5.0,
                4.0,
            ));
        }
        if labels {
            let galley = painter.layout_no_wrap(box_label(b), FontId::proportional(12.0), color);
            if let Some(at) = label_spot(r, galley.size(), video, &placed) {
                placed.push(Rect::from_min_size(at, galley.size()));
                painter.galley(at, galley, color);
            }
        }
    }
}

/// Where a label of `size` goes for the box `r`: above its top-left corner, else just inside
/// it, within `video` and clear of the `placed` labels; `None` when neither spot is free.
fn label_spot(r: Rect, size: egui::Vec2, video: Rect, placed: &[Rect]) -> Option<egui::Pos2> {
    let candidates = [
        pos2(r.min.x, r.min.y - size.y - 1.0),
        pos2(r.min.x + 2.0, r.min.y + 2.0),
    ];
    candidates.into_iter().find(|&at| {
        let rect = Rect::from_min_size(at, size);
        video.contains_rect(rect) && !placed.iter().any(|p| p.expand(2.0).intersects(rect))
    })
}

/// An alert's thumbnail: the picture with its kept boxes, inside `rect`.
pub fn paint_thumb(painter: &egui::Painter, tex: &TextureHandle, ev: &Evidence, rect: Rect) {
    let size = tex.size_vec2();
    let r = fit_rect(rect, size.x / size.y);
    painter.rect_filled(rect, 2.0, Color32::BLACK);
    painter.image(
        tex.id(),
        r,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    let best = ev.report.best_frame;
    for b in ev
        .report
        .boxes
        .iter()
        .filter(|b| b.frame == best && b.reason == detect::Reason::Kept)
    {
        if let Some(br) = to_screen(b.bbox, r, crate::render::FULL_VIEW) {
            painter.rect_stroke(
                br,
                0.0,
                Stroke::new(1.5, label_color(b.label)),
                StrokeKind::Inside,
            );
        }
    }
}

/// The picture at up to `max_w` wide with its boxes and their labels.
pub fn picture_view(ui: &mut Ui, tex: &TextureHandle, ev: &Evidence, max_w: f32) {
    let size = tex.size_vec2();
    let w = max_w.min(ui.available_width()).min(size.x.max(1.0) * 2.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, w * size.y / size.x), egui::Sense::hover());
    ui.painter().image(
        tex.id(),
        rect,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    // Text over a small picture is unreadable and spills out of it; the list says it all.
    let labels = rect.width() >= 400.0;
    paint_boxes(
        ui.painter(),
        ev,
        rect,
        crate::render::FULL_VIEW,
        1.0,
        labels,
    );
}

/// One line per box of the best frame: what, how sure, how big, whether it moved, and why
/// it did or didn't count.
pub fn box_list(ui: &mut Ui, ev: &Evidence) {
    let best = ev.report.best_frame;
    let mut any = false;
    for b in ev.report.boxes.iter().filter(|b| b.frame == best) {
        any = true;
        let mut line = format!(
            "{} {:.2} · {:.0}% high",
            label_name(b.label),
            b.score,
            (b.bbox[3] - b.bbox[1]) * 100.0
        );
        if let Some(m) = b.moved {
            line += &format!(" · moved {m:.2}");
        }
        line += &format!(" · {}", detect::report::reason_text(b.reason));
        let color = if b.reason == detect::Reason::Kept {
            label_color(b.label)
        } else {
            Color32::from_gray(160)
        };
        ui.colored_label(color, line);
    }
    if !any {
        ui.weak("The detector found nothing in the picture.");
    }
}

/// Burns `ev`'s boxes into its picture and saves it under Pictures/nvrlink.
///
/// # Errors
/// A message for the user when there is no picture or the file can't be written.
pub fn save_detection(ev: &Evidence, camera: &str) -> Result<PathBuf, String> {
    let picture = ev.picture.as_ref().ok_or("There is no picture to save.")?;
    let mut p = (**picture).clone();
    draw_boxes(&mut p, &ev.report.boxes, ev.report.best_frame);
    let dir = crate::snapshot::pictures_dir().join("nvrlink");
    let path =
        crate::snapshot::unique_path(&dir, &crate::snapshot::detection_file_name(camera, ev.wall));
    crate::snapshot::save_rgb(&p.rgb, p.width, p.height, &path)
        .map_err(|e| format!("Couldn't save the picture: {e:#}"))?;
    Ok(path)
}

/// The enlarged "Detection" window of one check.
pub struct Detail {
    camera: String,
    ev: Arc<Evidence>,
    tex: TextureHandle,
    /// The outcome of the last Save PNG.
    saved: Option<Result<PathBuf, String>>,
}

impl Detail {
    /// `None` when the check kept no picture.
    pub fn new(ctx: &Context, camera: String, ev: Arc<Evidence>) -> Option<Self> {
        let tex = texture_of(ctx, "detection", ev.picture.as_ref()?);
        Some(Self {
            camera,
            ev,
            tex,
            saved: None,
        })
    }

    /// Draws the window; false once the user closed it.
    pub fn show(&mut self, ctx: &Context) -> bool {
        let mut open = true;
        egui::Window::new("Detection")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                let event = self
                    .ev
                    .event
                    .map_or(String::new(), |e| format!(" · event {e}"));
                ui.label(format!(
                    "{} · {}{event} · {} ms · {}",
                    self.camera,
                    crate::clock::hms(self.ev.wall),
                    self.ev.total_ms,
                    self.ev.via
                ));
                picture_view(ui, &self.tex, &self.ev, DETAIL_MAX_W);
                ui.add_space(4.0);
                box_list(ui, &self.ev);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Save PNG").clicked() {
                        self.saved = Some(save_detection(&self.ev, &self.camera));
                    }
                    match &self.saved {
                        Some(Ok(path)) => {
                            ui.weak(format!("Saved to {}", path.display()));
                        }
                        Some(Err(why)) => {
                            ui.colored_label(crate::app::ERROR_TEXT, why);
                        }
                        None => {}
                    }
                });
            });
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video() -> Rect {
        Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 100.0))
    }

    #[test]
    fn a_label_goes_above_its_box_or_inside_when_there_is_no_room() {
        let size = vec2(50.0, 12.0);
        let low = Rect::from_min_size(pos2(40.0, 40.0), vec2(30.0, 30.0));
        assert_eq!(label_spot(low, size, video(), &[]), Some(pos2(40.0, 27.0)));
        let top = Rect::from_min_size(pos2(40.0, 3.0), vec2(30.0, 30.0));
        assert_eq!(label_spot(top, size, video(), &[]), Some(pos2(42.0, 5.0)));
    }

    #[test]
    fn a_label_never_leaves_the_picture_or_overlaps_another() {
        let size = vec2(50.0, 12.0);
        // Too far right to fit anywhere inside.
        let edge = Rect::from_min_size(pos2(190.0, 40.0), vec2(8.0, 8.0));
        assert_eq!(label_spot(edge, size, video(), &[]), None);
        // The first spot is taken: the second is used; both taken: none.
        let r = Rect::from_min_size(pos2(40.0, 40.0), vec2(60.0, 40.0));
        let first = Rect::from_min_size(pos2(40.0, 27.0), size);
        assert_eq!(
            label_spot(r, size, video(), &[first]),
            Some(pos2(42.0, 42.0))
        );
        let second = Rect::from_min_size(pos2(42.0, 42.0), size);
        assert_eq!(label_spot(r, size, video(), &[first, second]), None);
    }
}

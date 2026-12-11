//! Plain-text rendering of a [`CheckReport`] for the log file.
//!
//! One summary line per check, then one line per judged frame that had boxes, so a verdict
//! can be explained from the log alone. Pure formatting: no clock, no I/O.

use std::fmt::Write as _;

use crate::check::{BoxEvidence, CheckReport, Reason};

/// Most boxes written on one frame line; a busy scene must not flood the log.
const MAX_BOXES_PER_LINE: usize = 20;

/// What the caller knows about a check that the report does not.
#[derive(Debug, Clone, Copy)]
pub struct LogHeader<'a> {
    /// Camera key, e.g. `192.0.2.10:9000/ch0`.
    pub camera: &'a str,
    /// The recorder's event id, printed as `event=N` for a real event.
    pub event: Option<u64>,
    /// A test run; printed as `test` and wins over `event`.
    pub test: bool,
    /// Where the frames came from, e.g. `tile tap`.
    pub via: &'a str,
    /// Wall time of the whole check in milliseconds.
    pub total_ms: u32,
}

/// The words the log uses for a [`Reason`].
pub fn reason_text(r: Reason) -> &'static str {
    match r {
        Reason::Kept => "kept",
        Reason::LowScore => "low score",
        Reason::TooSmall => "too small",
        Reason::NotMoving => "not moving",
        Reason::KindOff => "kind off",
        Reason::Duplicate => "duplicate",
    }
}

/// Renders `r` as log lines: one summary line, then one line per judged frame that has
/// boxes (at most 20 boxes per line, then `+N more`). No line ends in a newline.
///
/// Numbers: score 2 decimals; box coordinates and height in whole percent of the frame;
/// `moved` 2 decimals.
pub fn log_lines(h: &LogHeader, r: &CheckReport) -> Vec<String> {
    let mut lines = vec![summary(h, r)];
    for (i, frame) in r.frames.iter().enumerate() {
        let boxes: Vec<&BoxEvidence> = r.boxes.iter().filter(|b| b.frame == i).collect();
        if boxes.is_empty() {
            continue;
        }
        let mut parts: Vec<String> = boxes
            .iter()
            .take(MAX_BOXES_PER_LINE)
            .map(|b| box_text(b))
            .collect();
        if boxes.len() > MAX_BOXES_PER_LINE {
            parts.push(format!("+{} more", boxes.len() - MAX_BOXES_PER_LINE));
        }
        lines.push(format!(
            "  f{i} t={}ms {}x{}: {}",
            frame.t_ms,
            frame.width,
            frame.height,
            parts.join("; ")
        ));
    }
    lines
}

fn summary(h: &LogHeader, r: &CheckReport) -> String {
    let pre = r.frames.iter().filter(|f| f.t_ms < 0).count();
    let crops: u32 = r.frames.iter().map(|f| u32::from(f.crops)).sum();
    let who = match (h.event, h.test) {
        (Some(id), false) => format!("event={id}"),
        _ => "test".to_owned(),
    };
    let verdict = if r.found.is_empty() {
        "nothing".to_owned()
    } else {
        r.found
            .iter()
            .map(|(label, score)| format!("{label:?} {score:.2}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "check cam={} {who} via={} frames={} pre={pre} crops={crops} ms={} early={} verdict={verdict}",
        h.camera,
        h.via,
        r.frames.len(),
        h.total_ms,
        if r.stopped_early { "yes" } else { "no" },
    )
}

fn box_text(b: &BoxEvidence) -> String {
    let [x0, y0, x1, y1] = b.bbox;
    let mut s = format!(
        "{:?} {:.2} box={:.0},{:.0},{:.0},{:.0} h={:.0}%",
        b.label,
        b.score,
        x0 * 100.0,
        y0 * 100.0,
        x1 * 100.0,
        y1 * 100.0,
        (y1 - y0) * 100.0,
    );
    if b.from_crop {
        s.push_str(" crop");
    }
    if let Some(t) = b.track {
        let _ = write!(s, " track={t}");
    }
    if let Some(m) = b.moved {
        let _ = write!(s, " moved={m:.2}");
    }
    let _ = write!(s, " {}", reason_text(b.reason));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Label;
    use crate::check::FrameInfo;

    fn frame(t_ms: i64, crops: u8) -> FrameInfo {
        FrameInfo {
            t_ms,
            width: 640,
            height: 360,
            ms: 50,
            crops,
        }
    }

    fn bx(frame: usize, label: Label, score: f32, bbox: [f32; 4], reason: Reason) -> BoxEvidence {
        BoxEvidence {
            frame,
            label,
            class: 0,
            score,
            bbox,
            from_crop: false,
            track: None,
            moved: None,
            reason,
        }
    }

    fn header(event: Option<u64>, test: bool, total_ms: u32) -> LogHeader<'static> {
        LogHeader {
            camera: "192.0.2.10:9000/ch0",
            event,
            test,
            via: "tile tap",
            total_ms,
        }
    }

    #[test]
    fn golden_event_summary() {
        let mut frames = vec![frame(-1000, 0), frame(-500, 1), frame(-250, 1)];
        frames.extend((0..5).map(|i| frame(i * 100, 0)));
        let r = CheckReport {
            found: vec![(Label::Person, 0.81), (Label::Vehicle, 0.66)],
            frames,
            stopped_early: true,
            ..CheckReport::default()
        };
        assert_eq!(
            log_lines(&header(Some(12), false, 412), &r),
            [
                "check cam=192.0.2.10:9000/ch0 event=12 via=tile tap frames=8 pre=3 crops=2 ms=412 early=yes verdict=Person 0.81, Vehicle 0.66"
            ]
        );
    }

    #[test]
    fn golden_test_summary_and_frame_line() {
        let mut kept = bx(
            2,
            Label::Person,
            0.81,
            [0.41, 0.52, 0.45, 0.66],
            Reason::Kept,
        );
        kept.from_crop = true;
        kept.track = Some(1);
        kept.moved = Some(0.62);
        let mut still = bx(
            2,
            Label::Vehicle,
            0.77,
            [0.10, 0.40, 0.30, 0.60],
            Reason::NotMoving,
        );
        still.track = Some(2);
        still.moved = Some(0.03);
        let r = CheckReport {
            frames: vec![
                frame(-1000, 0),
                frame(-750, 0),
                frame(-500, 0),
                frame(0, 0),
                frame(250, 0),
            ],
            boxes: vec![kept, still],
            ..CheckReport::default()
        };
        let lines = log_lines(&header(None, true, 230), &r);
        assert_eq!(
            lines[0],
            "check cam=192.0.2.10:9000/ch0 test via=tile tap frames=5 pre=3 crops=0 ms=230 early=no verdict=nothing"
        );
        assert_eq!(
            lines[1],
            "  f2 t=-500ms 640x360: Person 0.81 box=41,52,45,66 h=14% crop track=1 moved=0.62 kept; Vehicle 0.77 box=10,40,30,60 h=20% track=2 moved=0.03 not moving"
        );
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn frames_without_boxes_have_no_line() {
        let r = CheckReport {
            frames: vec![frame(0, 0), frame(100, 0), frame(200, 0)],
            boxes: vec![bx(
                1,
                Label::Animal,
                0.5,
                [0.0, 0.0, 0.1, 0.1],
                Reason::LowScore,
            )],
            ..CheckReport::default()
        };
        let lines = log_lines(&header(Some(1), false, 10), &r);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].starts_with("  f1 t=100ms "));
    }

    #[test]
    fn box_cap_adds_more_marker() {
        let boxes = (0..23)
            .map(|_| {
                bx(
                    0,
                    Label::Person,
                    0.5,
                    [0.0, 0.0, 0.1, 0.1],
                    Reason::Duplicate,
                )
            })
            .collect();
        let r = CheckReport {
            frames: vec![frame(0, 0), frame(100, 0)],
            boxes,
            ..CheckReport::default()
        };
        let line = &log_lines(&header(Some(1), false, 10), &r)[1];
        assert_eq!(line.matches("Person").count(), 20);
        assert!(line.ends_with("; +3 more"));
    }

    #[test]
    fn every_reason_has_its_text() {
        let all = [
            (Reason::Kept, "kept"),
            (Reason::LowScore, "low score"),
            (Reason::TooSmall, "too small"),
            (Reason::NotMoving, "not moving"),
            (Reason::KindOff, "kind off"),
            (Reason::Duplicate, "duplicate"),
        ];
        for (reason, text) in all {
            assert_eq!(reason_text(reason), text);
            let r = CheckReport {
                frames: vec![frame(0, 0), frame(1, 0)],
                boxes: vec![bx(0, Label::Person, 0.5, [0.0, 0.0, 0.1, 0.1], reason)],
                ..CheckReport::default()
            };
            assert!(log_lines(&header(None, true, 1), &r)[1].ends_with(&format!(" {text}")));
        }
    }
}

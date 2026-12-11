//! Scoring and the before/after table of the accuracy evaluation.
//!
//! A scene lists the kinds that are present *and moving*; a run lists the kinds a check
//! reported. Per kind, a kind in both is a true positive (TP), reported but not expected a
//! false positive (FP), expected but not reported a miss (FN).

use detect::Label;

/// What one check reported on one scene.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub found: Vec<Label>,
    /// Detector time of the whole check.
    pub ms: u32,
}

/// TP / FP / FN counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub tp: u32,
    pub fp: u32,
    pub fn_: u32,
}

impl Tally {
    /// Counts per kind over the three labels.
    pub fn of(expect: &[Label], found: &[Label]) -> Self {
        let mut t = Self::default();
        for l in [Label::Person, Label::Vehicle, Label::Animal] {
            match (expect.contains(&l), found.contains(&l)) {
                (true, true) => t.tp += 1,
                (false, true) => t.fp += 1,
                (true, false) => t.fn_ += 1,
                (false, false) => {}
            }
        }
        t
    }

    pub fn add(&mut self, o: Self) {
        self.tp += o.tp;
        self.fp += o.fp;
        self.fn_ += o.fn_;
    }

    /// Mistakes: false positives plus misses.
    pub fn errors(&self) -> u32 {
        self.fp + self.fn_
    }

    /// TP / (TP + FP); 1 when nothing was reported.
    pub fn precision(&self) -> f32 {
        ratio(self.tp, self.tp + self.fp)
    }

    /// TP / (TP + FN); 1 when nothing was expected.
    pub fn recall(&self) -> f32 {
        ratio(self.tp, self.tp + self.fn_)
    }
}

fn ratio(a: u32, b: u32) -> f32 {
    if b == 0 { 1.0 } else { a as f32 / b as f32 }
}

fn kinds(l: &[Label]) -> String {
    if l.is_empty() {
        "-".into()
    } else {
        l.iter()
            .map(|l| format!("{l:?}"))
            .collect::<Vec<_>>()
            .join("+")
    }
}

/// "ok", or the mistakes: `FP Vehicle`, `FN Person`.
fn verdict_cell(expect: &[Label], found: &[Label]) -> String {
    let mut parts = Vec::new();
    for l in [Label::Person, Label::Vehicle, Label::Animal] {
        match (expect.contains(&l), found.contains(&l)) {
            (false, true) => parts.push(format!("FP {l:?}")),
            (true, false) => parts.push(format!("FN {l:?}")),
            _ => {}
        }
    }
    if parts.is_empty() {
        "ok".into()
    } else {
        parts.join(", ")
    }
}

/// One scene's results for the table.
pub struct Row {
    pub scene: String,
    pub expect: Vec<Label>,
    pub before: Outcome,
    pub after: Outcome,
}

/// Totals over all rows: (before, after) tallies.
pub fn totals(rows: &[Row]) -> (Tally, Tally) {
    let (mut b, mut a) = (Tally::default(), Tally::default());
    for r in rows {
        b.add(Tally::of(&r.expect, &r.before.found));
        a.add(Tally::of(&r.expect, &r.after.found));
    }
    (b, a)
}

/// The fixed-width table plus totals, as one string.
pub fn table(model: &str, rows: &[Row]) -> String {
    let mut out = format!("model: {model}\n");
    out += &format!(
        "{:<22} | {:<14} | {:<22} | {:<22} | {:>9} | {:>8}\n",
        "scene", "expected", "before", "after", "before ms", "after ms"
    );
    out += &format!("{}\n", "-".repeat(110));
    for r in rows {
        out += &format!(
            "{:<22} | {:<14} | {:<22} | {:<22} | {:>9} | {:>8}\n",
            r.scene,
            kinds(&r.expect),
            verdict_cell(&r.expect, &r.before.found),
            verdict_cell(&r.expect, &r.after.found),
            r.before.ms,
            r.after.ms
        );
    }
    out += &format!("{}\n", "-".repeat(110));
    let (b, a) = totals(rows);
    let n = rows.len().max(1) as u32;
    let ms = |f: fn(&Row) -> u32| rows.iter().map(f).sum::<u32>() / n;
    for (name, t, m) in [
        ("before", b, ms(|r| r.before.ms)),
        ("after", a, ms(|r| r.after.ms)),
    ] {
        out += &format!(
            "{name:<7} TP {:>2}  FP {:>2}  FN {:>2}  precision {:>5.1}%  recall {:>5.1}%  mean {m} ms per check\n",
            t.tp,
            t.fp,
            t.fn_,
            t.precision() * 100.0,
            t.recall() * 100.0
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tally_counts_per_kind() {
        let t = Tally::of(
            &[Label::Person, Label::Animal],
            &[Label::Person, Label::Vehicle],
        );
        assert_eq!(
            t,
            Tally {
                tp: 1,
                fp: 1,
                fn_: 1
            }
        );
        assert_eq!(t.errors(), 2);
        assert_eq!(Tally::of(&[], &[]), Tally::default());
    }

    #[test]
    fn precision_and_recall_of_nothing_are_one() {
        let t = Tally::default();
        assert_eq!((t.precision(), t.recall()), (1.0, 1.0));
        let t = Tally {
            tp: 1,
            fp: 1,
            fn_: 3,
        };
        assert_eq!((t.precision(), t.recall()), (0.5, 0.25));
    }

    #[test]
    fn the_table_names_the_mistakes() {
        let rows = [Row {
            scene: "s".into(),
            expect: vec![Label::Person],
            before: Outcome {
                found: vec![Label::Vehicle],
                ms: 10,
            },
            after: Outcome {
                found: vec![Label::Person],
                ms: 20,
            },
        }];
        let t = table("Standard", &rows);
        assert!(t.contains("FN Person, FP Vehicle"), "{t}");
        assert!(t.contains("ok"), "{t}");
        let (b, a) = totals(&rows);
        assert_eq!((b.errors(), a.errors()), (2, 0));
    }
}

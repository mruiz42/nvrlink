//! What's new: whats-new.md, built into the app and shown under ⚙ Settings → What's new.
//! It is the short version, in plain words; the details are in CHANGELOG.md.
//!
//! Reads the part of Markdown these files use: `##` versions, `###` sections, paragraphs,
//! `-` bullets (one level of nesting) whose lines wrap with an indent, `**bold**`,
//! `` `code` `` and `*italic*`. Anything else shows as plain text.

use std::sync::LazyLock;

use eframe::egui::{self, FontId, TextFormat, text::LayoutJob};

/// What's new as it was when this build was made.
const TEXT: &str = include_str!("../whats-new.md");

/// Every version, newest first.
pub static RELEASES: LazyLock<Vec<Release>> = LazyLock::new(|| parse(TEXT));

#[derive(Debug, PartialEq)]
pub struct Release {
    /// As in the heading, e.g. "0.6.0".
    pub version: String,
    /// What the heading has in brackets after the version: a date, or "unreleased".
    pub when: Option<String>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, PartialEq)]
pub enum Block {
    /// A `###` heading.
    Heading(String),
    /// A paragraph, its lines joined.
    Para(String),
    /// A bullet, its lines joined; depth 0, or 1 when nested.
    Bullet { depth: u8, text: String },
}

fn parse(text: &str) -> Vec<Release> {
    let mut out: Vec<Release> = Vec::new();
    // The last block takes the next line as its continuation (no blank line in between).
    let mut open = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(head) = line.strip_prefix("## ") {
            let (version, when) = match head.split_once(" (") {
                Some((v, rest)) => (v, Some(rest.trim_end_matches(')').to_owned())),
                None => (head, None),
            };
            out.push(Release {
                version: version.trim().to_owned(),
                when,
                blocks: Vec::new(),
            });
            open = false;
            continue;
        }
        // Text before the first version (the title) isn't shown.
        let Some(release) = out.last_mut() else {
            continue;
        };
        let blocks = &mut release.blocks;
        if trimmed.is_empty() {
            open = false;
        } else if let Some(h) = line.strip_prefix("### ") {
            blocks.push(Block::Heading(h.trim().to_owned()));
            open = false;
        } else if let Some(item) = trimmed.strip_prefix("- ") {
            let depth = u8::from(line.starts_with(' '));
            blocks.push(Block::Bullet {
                depth,
                text: item.trim().to_owned(),
            });
            open = true;
        } else if open {
            match blocks.last_mut() {
                Some(Block::Para(t) | Block::Bullet { text: t, .. }) => {
                    t.push(' ');
                    t.push_str(trimmed);
                }
                _ => blocks.push(Block::Para(trimmed.to_owned())),
            }
        } else {
            blocks.push(Block::Para(trimmed.to_owned()));
            open = true;
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Code,
    Italic,
}

/// Splits a line of text into runs of one style. A marker with no partner stays as text.
pub fn spans(text: &str) -> Vec<(Style, &str)> {
    let mut out = Vec::new();
    let mut plain_from = 0;
    let mut i = 0;
    let b = text.as_bytes();
    while i < b.len() {
        // (style, marker length, where the content ends) when a run starts at i.
        let run = match b[i] {
            b'`' => text[i + 1..].find('`').map(|e| (Style::Code, 1, i + 1 + e)),
            b'*' if b.get(i + 1) == Some(&b'*') => text[i + 2..]
                .find("**")
                .filter(|&e| e > 0)
                .map(|e| (Style::Bold, 2, i + 2 + e)),
            // `*word …*`: no space just inside either star, so "a * b" stays as it is.
            b'*' if b.get(i + 1).is_some_and(|c| !c.is_ascii_whitespace()) => text[i + 1..]
                .find('*')
                .filter(|&e| !b[i + e].is_ascii_whitespace())
                .map(|e| (Style::Italic, 1, i + 1 + e)),
            _ => None,
        };
        match run {
            Some((style, len, end)) => {
                if plain_from < i {
                    out.push((Style::Plain, &text[plain_from..i]));
                }
                out.push((style, &text[i + len..end]));
                i = end + len;
                plain_from = i;
            }
            // Markers are ASCII, so stepping a whole character keeps `i` on a boundary.
            None => i += text[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    if plain_from < text.len() {
        out.push((Style::Plain, &text[plain_from..]));
    }
    out
}

/// One block's text with its bold, code and italic runs, at `size` points.
fn job(ui: &egui::Ui, text: &str, size: f32) -> LayoutJob {
    let v = ui.visuals();
    let mut job = LayoutJob::default();
    for (style, s) in spans(text) {
        let mut f = TextFormat {
            font_id: FontId::proportional(size),
            color: v.text_color(),
            ..Default::default()
        };
        match style {
            Style::Plain => {}
            Style::Bold => f.color = v.strong_text_color(),
            Style::Italic => f.italics = true,
            Style::Code => {
                f.font_id = FontId::monospace(size - 1.0);
                f.background = v.code_bg_color;
            }
        }
        job.append(s, 0.0, f);
    }
    job
}

/// One version's sections, paragraphs and bullets.
pub fn show_release(ui: &mut egui::Ui, r: &Release) {
    for block in &r.blocks {
        match block {
            Block::Heading(h) => {
                ui.add_space(6.0);
                ui.label(egui::RichText::new(h).size(14.5).strong());
                ui.add_space(2.0);
            }
            Block::Para(t) => {
                ui.add_space(2.0);
                ui.add(egui::Label::new(job(ui, t, 13.5)).wrap());
                ui.add_space(2.0);
            }
            Block::Bullet { depth, text } => {
                ui.horizontal_top(|ui| {
                    ui.add_space(4.0 + f32::from(*depth) * 18.0);
                    ui.label(if *depth == 0 { "•" } else { "◦" });
                    ui.add(egui::Label::new(job(ui, text, 13.5)).wrap());
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_notes_have_this_version() {
        let version = env!("CARGO_PKG_VERSION");
        assert!(
            RELEASES.iter().any(|r| r.version == version),
            "whats-new.md has no section for {version}"
        );
        for r in RELEASES.iter() {
            assert!(!r.blocks.is_empty(), "{} is empty", r.version);
            assert!(
                r.version.starts_with(|c: char| c.is_ascii_digit()),
                "{}",
                r.version
            );
        }
        let versions: std::collections::HashSet<_> = RELEASES.iter().map(|r| &r.version).collect();
        assert_eq!(versions.len(), RELEASES.len(), "a version is listed twice");
    }

    #[test]
    fn the_notes_list_the_same_versions_as_the_changelog() {
        let heads = |r: &[Release]| -> Vec<_> {
            r.iter()
                .map(|r| (r.version.clone(), r.when.clone()))
                .collect()
        };
        let full = parse(include_str!("../../../CHANGELOG.md"));
        assert_eq!(heads(&RELEASES), heads(&full));
    }

    #[test]
    fn the_notes_stay_short() {
        for r in RELEASES.iter() {
            for block in &r.blocks {
                let (Block::Heading(t) | Block::Para(t) | Block::Bullet { text: t, .. }) = block;
                let n = t.chars().count();
                assert!(n <= 100, "{}: {n} characters, at most 100: {t}", r.version);
            }
        }
    }

    fn bullet(depth: u8, text: &str) -> Block {
        Block::Bullet {
            depth,
            text: text.into(),
        }
    }

    #[test]
    fn sections_bullets_and_wrapped_lines() {
        let text = "# Changelog\n\n## 1.2.0 (unreleased)\n\nShort summary\nover two lines.\n\
                    ### Alerts\n- one\n  two\n  - nested\n    more\n- three\n\nKnown limitations:\n\
                    - none\n\n## 1.1.0\n\n- old\n";
        let r = parse(text);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].version, "1.2.0");
        assert_eq!(r[0].when.as_deref(), Some("unreleased"));
        assert_eq!(
            r[0].blocks,
            vec![
                Block::Para("Short summary over two lines.".into()),
                Block::Heading("Alerts".into()),
                bullet(0, "one two"),
                bullet(1, "nested more"),
                bullet(0, "three"),
                Block::Para("Known limitations:".into()),
                bullet(0, "none"),
            ]
        );
        assert_eq!(r[1].version, "1.1.0");
        assert_eq!(r[1].when, None);
        assert_eq!(r[1].blocks, vec![bullet(0, "old")]);
    }

    #[test]
    fn bold_code_and_italic_runs() {
        use Style::*;
        assert_eq!(
            spans("**Bold:** use `--flag` and *this* one"),
            vec![
                (Bold, "Bold:"),
                (Plain, " use "),
                (Code, "--flag"),
                (Plain, " and "),
                (Italic, "this"),
                (Plain, " one"),
            ]
        );
        // A star inside code is code, not the start of italics.
        assert_eq!(
            spans("range (`192.0.2.*`, up to a /22)"),
            vec![
                (Plain, "range ("),
                (Code, "192.0.2.*"),
                (Plain, ", up to a /22)")
            ]
        );
    }

    #[test]
    fn markers_without_a_partner_stay_as_text() {
        use Style::*;
        for s in ["a * b", "2 * 3 *", "x** y", "**", "`open", "a *b", "1 *2 *"] {
            assert_eq!(spans(s), vec![(Plain, s)], "{s:?}");
        }
        assert_eq!(spans(""), vec![]);
        assert_eq!(spans("→ ✓ `é`"), vec![(Plain, "→ ✓ "), (Code, "é")]);
    }
}

//! Moments: a burst of events, on one camera or several, played as one reel. Each event
//! plays through on its own camera, then the next one starts, without the time between.
//!
//! A Moment is made from the event list whenever it is drawn ([`group`]), so it covers the
//! cameras on screen and the kinds shown. The one being played is a [`Reel`]:
//! `Playback::reel` is `Some` from a click on a Moment until its last event has ended, or
//! until anything else moves the playhead. `Playback::seek` and its like end it, and the
//! reel's own moves put it back (see `play_reel`).

use std::ops::Range;

use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Rect, Sense, Stroke, StrokeKind, pos2, vec2,
};

use super::{ACCENT, Event, Item, Kind, Playback, duration};
use crate::clock::{Day, hms};
use crate::layout::ChannelKey;

/// An event that starts within this many seconds after the ones before it have ended
/// belongs to the same Moment.
const GAP: i64 = 45;

/// The next event needs no seek when playback is this close before its start.
const NEAR: i64 = 3;

/// The bursts among `items` (newest first, as the event list has them), as ranges of it:
/// newest first too. A range of one is an event on its own.
///
/// An event belongs with the ones before it when it overlaps any of them, not only the
/// last: a short event during a long one doesn't end the burst.
pub fn group(items: &[Item]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut ends = i64::MIN;
    for (i, it) in items.iter().enumerate().rev() {
        match out.last_mut() {
            Some(r) if it.start <= ends + GAP => r.start = i,
            _ => {
                out.push(i..i + 1);
                ends = i64::MIN;
            }
        }
        ends = ends.max(it.end);
    }
    out.reverse();
    out
}

/// The burst that item `n` is in.
fn group_of(items: &[Item], n: usize) -> Range<usize> {
    let found = group(items).into_iter().find(|r| r.contains(&n));
    found.unwrap_or(n..n + 1)
}

/// A Moment being played.
pub struct Reel {
    /// The cameras it is made from: those on screen in the grid. Kept while its cameras
    /// are shown alone, one after the other.
    rows: Vec<(ChannelKey, String)>,
    /// The days and the earliest time its list covers. Playing an event from before
    /// midnight turns the day shown back, and that mustn't drop the events after it.
    days: Vec<Day>,
    since: Option<i64>,
    /// In the order they play: oldest first. Never empty.
    events: Vec<Item>,
    /// The one playing.
    at: usize,
    /// Those played to their end since the last jump.
    played: Vec<Item>,
    /// Its cameras are shown alone: going back to the grid ends it.
    alone: bool,
}

/// What a reel does at a position.
#[derive(Debug, PartialEq)]
enum Turn {
    /// The event is still playing.
    Stay,
    /// Playback has run into this event by itself.
    Into(usize),
    /// Seek to this event.
    Cut(usize),
    /// That was the last one.
    Over,
}

impl Reel {
    fn current(&self) -> &Item {
        &self.events[self.at]
    }

    pub fn days(&self) -> &[Day] {
        &self.days
    }

    pub fn since(&self) -> Option<i64> {
        self.since
    }

    /// What to do at `pos`, with these cameras on screen.
    fn turn(&self, pos: i64, on_screen: &[(ChannelKey, String)]) -> Turn {
        let now = self.current();
        // (Some events are listed without a length.)
        if pos <= now.end.max(now.start + 3) {
            return Turn::Stay;
        }
        // Footage that has just been played isn't played again for another event in it: a
        // camera often reports motion and a person for the same few seconds.
        let seen = |e: &Item| {
            let mut played = self.played.iter().chain([now]);
            played.any(|p| p.key == e.key && p.start <= e.start && e.end <= p.end)
        };
        let Some(i) = (self.at + 1..self.events.len()).find(|&i| !seen(&self.events[i])) else {
            return Turn::Over;
        };
        let next = &self.events[i];
        let running = if next.key == now.key {
            (next.start - NEAR..=next.end).contains(&pos)
        } else {
            on_screen.iter().any(|(k, _)| *k == next.key)
                && (next.start - NEAR..=next.start + 1).contains(&pos)
        };
        if running { Turn::Into(i) } else { Turn::Cut(i) }
    }

    fn move_on(&mut self, to: usize) {
        self.played.push(self.current().clone());
        self.at = to;
    }

    fn jump(&mut self, to: usize) {
        self.played.clear();
        self.at = to;
    }

    /// Where the event playing is in `items`.
    fn find(&self, items: &[Item]) -> Option<usize> {
        let now = self.current();
        let at = |f: &dyn Fn(&Item) -> bool| items.iter().position(|i| i.key == now.key && f(i));
        at(&|i| i.start == now.start && i.kinds == now.kinds)
            .or_else(|| at(&|i| i.start == now.start))
            // Its kind was hidden, or it was listed in two halves: another event of the
            // camera at that time.
            .or_else(|| at(&|i| i.start <= now.end && now.start <= i.end))
    }

    /// Make it again from what is listed now. False when that leaves nothing to play as a
    /// reel: the event playing is gone, or on its own.
    fn reform(&mut self, items: &[Item]) -> bool {
        let Some(n) = self.find(items) else {
            return false;
        };
        let r = group_of(items, n);
        if r.len() < 2 {
            return false;
        }
        self.at = r.end - 1 - n;
        self.events = items[r].iter().rev().cloned().collect();
        true
    }
}

/// A row of the event list.
#[derive(Debug, PartialEq)]
pub enum Row {
    /// An event, by its place among the items; `inside` an opened Moment.
    Event { item: usize, inside: bool },
    /// A Moment of these items.
    Moment(Range<usize>),
}

/// The row that shows item `n`: its own, else its Moment's.
pub fn row_of(list: &[Row], n: usize) -> Option<usize> {
    list.iter()
        .position(|r| matches!(r, Row::Event { item, .. } if *item == n))
        .or_else(|| {
            list.iter()
                .position(|r| matches!(r, Row::Moment(m) if m.contains(&n)))
        })
}

/// What was done with a Moment's row.
pub enum Click {
    Play,
    /// Play it with its cameras shown alone (the first click already plays it).
    Alone,
    /// Show or hide its events.
    Open,
}

/// Each distinct value once, in order.
fn distinct<T: PartialEq>(all: impl Iterator<Item = T>) -> Vec<T> {
    let mut out = Vec::new();
    for v in all {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// Where each event goes on a reel's bar of `width`: as wide as it is long, and never too
/// narrow to click. They fill the bar.
fn spans(events: &[Item], width: f32) -> Vec<(f32, f32)> {
    const EASY: f32 = 14.0;
    let long = |e: &Item| (e.end - e.start).max(1) as f32;
    let least = EASY.min(width / events.len().max(1) as f32);
    let rest = width - least * events.len() as f32;
    let total: f32 = events.iter().map(long).sum();
    let mut x = 0.0;
    events
        .iter()
        .map(|e| {
            let from = x;
            x += least + rest * long(e) / total;
            (from, x)
        })
        .collect()
}

/// `text` from `at`, cut off with "…" at `width`.
fn text_within(p: &egui::Painter, at: egui::Pos2, width: f32, text: String, size: f32, grey: u8) {
    let color = Color32::from_gray(grey);
    let mut job = egui::text::LayoutJob::simple_singleline(text, FontId::proportional(size), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    let galley = p.layout_job(job);
    p.galley(at, galley, color);
}

/// A burst around `at` for the sample day: what the `i`th camera saw of it.
pub fn demo_burst(at: i64, i: usize) -> Vec<Event> {
    let ev = |from: i64, to: i64, kind: Kind| Event {
        start: at + from,
        end: at + to,
        kind,
    };
    match i {
        0 => vec![ev(0, 12, Kind::Person), ev(50, 62, Kind::Motion)],
        // At the same time as the first camera's.
        1 => vec![ev(6, 20, Kind::Person)],
        2 => vec![ev(75, 90, Kind::Vehicle)],
        _ => Vec::new(),
    }
}

impl Playback {
    /// Whether a Moment is playing.
    pub fn in_reel(&self) -> bool {
        self.reel.is_some()
    }

    /// Stop following the Moment: playback goes on from where it is.
    pub fn leave_reel(&mut self) {
        self.reel = None;
    }

    /// The cameras the event list and ↑ / ↓ go by: those on screen, or the Moment's.
    pub(super) fn listed_rows(&self, rows: &[(ChannelKey, String)]) -> Vec<(ChannelKey, String)> {
        self.reel.as_ref().map_or(rows, |r| &r.rows).to_vec()
    }

    /// Play the reel's event from just before it starts.
    fn play_reel(&mut self, reel: Reel) {
        let item = reel.current().clone();
        self.select(&item); // (This ends any reel.)
        self.reel = Some(reel);
    }

    /// Play the Moment made of these `items` (newest first) from its first event.
    pub(super) fn play_moment(&mut self, rows: &[(ChannelKey, String)], items: &[Item]) {
        if items.is_empty() {
            return;
        }
        let reel = Reel {
            rows: self.listed_rows(rows),
            days: self.list_days(),
            since: self.list_since(),
            events: items.iter().rev().cloned().collect(),
            at: 0,
            played: Vec::new(),
            alone: false,
        };
        self.play_reel(reel);
    }

    /// Jump to event `to` of the Moment playing.
    fn jump_in_reel(&mut self, to: usize) {
        if let Some(mut reel) = self.reel.take() {
            reel.jump(to);
            self.play_reel(reel);
        }
    }

    /// ◀ / ▶ inside the Moment playing. False at its ends, and without one.
    pub(super) fn step_in_reel(&mut self, later: bool) -> bool {
        let Some(r) = &self.reel else { return false };
        let to = if later {
            Some(r.at + 1).filter(|&i| i < r.events.len())
        } else {
            r.at.checked_sub(1)
        };
        if let Some(i) = to {
            self.jump_in_reel(i);
        }
        to.is_some()
    }

    /// Which of `items` is the selected one.
    pub(super) fn selected_index(&self, items: &[Item]) -> Option<usize> {
        match &self.reel {
            Some(r) => r.find(items),
            None => self.selected_row(items),
        }
    }

    /// Step to item `n`: a Moment reached from outside plays as one, as when its row is
    /// clicked. Inside one whose reel was left, each event plays on its own.
    pub(super) fn step_to(&mut self, rows: &[(ChannelKey, String)], items: &[Item], n: usize) {
        let r = group_of(items, n);
        let inside = match self.selected_index(items) {
            Some(i) => r.contains(&i),
            None => {
                let ends = items[r.clone()].iter().map(|i| i.end).max();
                let starts = items[r.end - 1].start - 2;
                (starts..=ends.unwrap_or(starts)).contains(&self.position())
            }
        };
        if r.len() < 2 || inside {
            self.select(&items[n]);
        } else {
            self.play_moment(rows, &items[r]);
        }
    }

    /// Called every frame once the position is known, with the cameras on screen and the
    /// one shown alone: goes on to the next event when one has ended. True when it did.
    pub fn run_reel(&mut self, rows: &[(ChannelKey, String)], alone: Option<&str>) -> bool {
        let Some(mut reel) = self.reel.take() else {
            return false;
        };
        let camera = &reel.current().key;
        match alone {
            // Another camera was picked to be shown alone.
            Some(k) if k != camera => return false,
            Some(_) => reel.alone = true,
            // Back to the grid.
            None if reel.alone => return false,
            // Another page, or a camera taken off the grid.
            None if !rows.iter().any(|(k, _)| k == camera) => return false,
            None => reel.rows = rows.to_vec(),
        }
        // While a day's list is fetched again, the events as they were.
        if self.are_listed(&reel.days) {
            let items = self.items_within(&reel.rows, &reel.days, reel.since);
            if !reel.reform(&items) {
                return false;
            }
        }
        let turn = if self.paused || self.is_seeking() {
            Turn::Stay
        } else {
            reel.turn(self.position(), rows)
        };
        match turn {
            Turn::Stay => {}
            Turn::Over => return true,
            Turn::Into(i) => {
                reel.move_on(i);
                let item = reel.current();
                self.selected = Some(item.clone());
                self.follow = Some(item.key.clone());
                self.select_request = Some(item.key.clone());
            }
            Turn::Cut(i) => {
                // The list stays where the user scrolled it.
                let scroll = (self.scroll_to_selected, self.scroll_near);
                reel.move_on(i);
                self.play_reel(reel);
                (self.scroll_to_selected, self.scroll_near) = scroll;
                return true;
            }
        }
        self.reel = Some(reel);
        turn != Turn::Stay
    }

    // ---- widgets -------------------------------------------------------------------

    /// The event list's rows: a Moment is one, with its events below it when opened.
    pub(super) fn list_of(&self, items: &[Item]) -> Vec<Row> {
        let mut out = Vec::new();
        for r in group(items) {
            let inside = r.len() > 1;
            if inside {
                out.push(Row::Moment(r.clone()));
                if !self.is_open(&items[r.clone()]) {
                    continue;
                }
            }
            out.extend(r.map(|item| Row::Event { item, inside }));
        }
        out
    }

    /// (By any of its events: it may have been made anew since.)
    fn is_open(&self, moment: &[Item]) -> bool {
        let open = |i: &Item| {
            self.opened
                .iter()
                .any(|(k, t)| *k == i.key && *t == i.start)
        };
        moment.iter().any(open)
    }

    pub(super) fn toggle_open(&mut self, moment: &[Item]) {
        if self.is_open(moment) {
            self.opened
                .retain(|(k, t)| !moment.iter().any(|i| i.key == *k && i.start == *t));
        } else if let Some(first) = moment.last() {
            self.opened.push((first.key.clone(), first.start));
        }
    }

    /// A Moment's row in the event list.
    pub(super) fn moment_row(
        &self,
        ui: &mut egui::Ui,
        row_h: f32,
        moment: &[Item],
        current: bool,
        several: bool,
    ) -> Option<Click> {
        let first = moment.last()?;
        let end = moment.iter().map(|i| i.end).max()?;
        let (rect, resp) =
            ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
        let arrow = Rect::from_min_max(pos2(rect.max.x - 26.0, rect.min.y), rect.max);
        let id = ui.scope_id().with(("moment", &first.key, first.start));
        let arrow_resp = ui.interact(arrow, id, Sense::click());
        let open = self.is_open(moment);
        let playing = self.reel.as_ref().is_some_and(|r| r.find(moment).is_some());

        let p = ui.painter();
        if current || playing {
            p.rect_filled(rect, 4.0, ACCENT.gamma_multiply(0.35));
        } else if resp.hovered() || arrow_resp.hovered() {
            p.rect_filled(rect, 4.0, Color32::from_white_alpha(12));
        }
        // A piece for each event, the first at the bottom as in the list.
        let bar = Rect::from_min_size(rect.min + vec2(4.0, 6.0), vec2(4.0, row_h - 12.0));
        let h = bar.height() / moment.len() as f32;
        for (n, i) in moment.iter().enumerate() {
            let top = bar.min + vec2(0.0, h * n as f32);
            p.rect_filled(Rect::from_min_size(top, vec2(4.0, h)), 0.0, i.color());
        }
        let width = arrow.min.x - rect.min.x - 16.0;
        text_within(
            p,
            rect.min + vec2(16.0, 4.0),
            width,
            format!(
                "{}–{}  {} events",
                self.list_time(first.start),
                hms(end),
                moment.len()
            ),
            13.0,
            225,
        );
        let kinds = distinct(moment.iter().rev().map(Item::label)).join(", ");
        let cameras = distinct(moment.iter().rev().map(|i| i.camera.as_str())).join(", ");
        let about = if several {
            format!("{cameras} · {kinds}")
        } else {
            kinds
        };
        text_within(
            p,
            rect.min + vec2(16.0, 20.0),
            width,
            about.clone(),
            11.5,
            150,
        );
        p.text(
            arrow.center(),
            Align2::CENTER_CENTER,
            if open { "▼" } else { "▶" },
            FontId::proportional(12.0),
            Color32::from_gray(if arrow_resp.hovered() { 255 } else { 170 }),
        );

        let mut tip = format!("{about}\nA Moment: its events play one after another");
        if several {
            tip.push_str("\nDouble-click to watch each camera alone");
        }
        let resp = resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip);
        let arrow_resp = arrow_resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(if open {
                "Hide its events"
            } else {
                "Show its events"
            });
        if arrow_resp.clicked() {
            Some(Click::Open)
        } else if several && resp.double_clicked() {
            Some(Click::Alone)
        } else {
            resp.clicked().then_some(Click::Play)
        }
    }

    /// The bar of the Moment playing, above the timeline: a piece for each event, to jump
    /// to it, and the way out.
    pub fn reel_bar(&mut self, ui: &mut egui::Ui) {
        /// As the timeline's, for its camera names.
        const LABEL_W: f32 = 110.0;
        const HEIGHT: f32 = 20.0;
        let Some(reel) = &self.reel else { return };
        let pos = self.position();
        let mut leave = false;
        let mut jump = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let (label, _) = ui.allocate_exact_size(vec2(LABEL_W, HEIGHT), Sense::hover());
            ui.painter().text(
                label.left_center() + vec2(4.0, 0.0),
                Align2::LEFT_CENTER,
                format!("Moment  {} of {}", reel.at + 1, reel.events.len()),
                FontId::proportional(12.0),
                Color32::from_gray(225),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                leave = ui
                    .button("Leave Moment")
                    .on_hover_text("Play on from here as usual (Esc)")
                    .clicked();
                ui.add_space(8.0);
                let (bar, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), HEIGHT), Sense::click());
                let rects: Vec<Rect> = spans(&reel.events, bar.width())
                    .into_iter()
                    .map(|(a, b)| {
                        Rect::from_min_max(
                            pos2(bar.min.x + a, bar.min.y + 2.0),
                            pos2(bar.min.x + b - 2.0, bar.max.y - 2.0),
                        )
                    })
                    .collect();
                let p = ui.painter_at(bar.expand(1.0));
                for (i, (r, e)) in rects.iter().zip(&reel.events).enumerate() {
                    let now = i == reel.at;
                    let strength = if now { 0.55 } else { 0.3 };
                    p.rect_filled(*r, 2.0, e.color().gamma_multiply(strength));
                    // Where it starts.
                    let notch = Rect::from_min_size(r.min, vec2(3.0, r.height()));
                    p.rect_filled(notch, 1.0, e.color());
                    text_within(
                        &p.with_clip_rect(*r),
                        r.min + vec2(8.0, 1.0),
                        r.width() - 10.0,
                        e.camera.clone(),
                        11.0,
                        if now { 255 } else { 180 },
                    );
                    if now {
                        let part = (pos - e.start) as f32 / (e.end - e.start).max(1) as f32;
                        let x = r.min.x + r.width() * part.clamp(0.0, 1.0);
                        p.line_segment(
                            [pos2(x, r.min.y), pos2(x, r.max.y)],
                            Stroke::new(2.0, Color32::from_rgb(255, 210, 80)),
                        );
                        let line = Stroke::new(1.0, Color32::WHITE);
                        p.rect_stroke(*r, 2.0, line, StrokeKind::Inside);
                    }
                }
                let at = |pt: egui::Pos2| rects.iter().position(|r| pt.x <= r.max.x + 2.0);
                if resp.clicked() {
                    jump = resp.interact_pointer_pos().and_then(at);
                }
                if let Some(e) = resp.hover_pos().and_then(at).map(|i| &reel.events[i]) {
                    resp.on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text_at_pointer(format!(
                            "{} · {} · {}, {}\nClick to play it from the start",
                            e.label(),
                            e.camera,
                            hms(e.start),
                            duration((e.end - e.start).max(1)),
                        ));
                }
            });
        });
        ui.add_space(2.0);
        if leave {
            self.leave_reel();
        } else if let Some(i) = jump {
            self.jump_in_reel(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::super::{demo_recording, list_items};
    use super::*;

    /// 15:00 on some past day.
    const T: i64 = 20_000 * 86_400 + 15 * 3600;

    fn ev(start: i64, end: i64, kind: Kind) -> Event {
        Event { start, end, kind }
    }

    fn rows(keys: &[&str]) -> Vec<(ChannelKey, String)> {
        keys.iter()
            .map(|k| (k.to_string(), format!("Cam {k}")))
            .collect()
    }

    /// The list of these events (camera, start, end, kind), times from `T`.
    fn items_of(events: &[(&str, i64, i64, Kind)], show: &[bool; 4]) -> Vec<Item> {
        let mut all: HashMap<ChannelKey, Vec<Event>> = HashMap::new();
        for &(k, a, b, kind) in events {
            all.entry(k.into())
                .or_default()
                .push(ev(T + a, T + b, kind));
        }
        list_items(&rows(&["a", "b", "c"]), (&all, &HashMap::new()), show)
    }

    /// The bursts of these events, each as its starts from `T`, in the order they play.
    fn bursts(events: &[(&str, i64, i64, Kind)]) -> Vec<Vec<i64>> {
        let items = items_of(events, &[true; 4]);
        let all = group(&items);
        // Every item is in one burst.
        let covered: Vec<usize> = all.iter().cloned().flatten().collect();
        assert_eq!(covered, (0..items.len()).collect::<Vec<_>>());
        all.into_iter()
            .rev()
            .map(|r| items[r].iter().rev().map(|i| i.start - T).collect())
            .collect()
    }

    use Kind::{Motion, Person, Vehicle};

    #[test]
    fn nothing_and_one_event() {
        assert!(group(&[]).is_empty());
        assert_eq!(bursts(&[("a", 0, 10, Motion)]), [[0]]);
    }

    #[test]
    fn up_to_45_seconds_after_the_end_is_the_same_moment() {
        let at = |gap: i64| bursts(&[("a", 0, 10, Motion), ("b", 10 + gap, 90, Person)]);
        assert_eq!(at(0), [vec![0, 10]]);
        assert_eq!(at(44), [vec![0, 54]]);
        assert_eq!(at(45), [vec![0, 55]]);
        assert_eq!(at(46), [vec![0], vec![56]]);
    }

    #[test]
    fn the_gap_counts_from_the_end_not_the_start() {
        // Starts ten minutes apart.
        assert_eq!(
            bursts(&[("a", 0, 590, Motion), ("a", 600, 610, Motion)]),
            [[0, 600]]
        );
    }

    #[test]
    fn a_short_event_during_a_long_one_does_not_end_the_moment() {
        let all = bursts(&[
            ("a", 0, 300, Motion),
            ("b", 10, 20, Person),
            // 180 s after b's, but during a's.
            ("c", 200, 210, Person),
            ("b", 345, 350, Person),
            ("b", 396, 400, Person),
        ]);
        assert_eq!(all, [vec![0, 10, 200, 345], vec![396]]);
    }

    #[test]
    fn a_chain_of_small_gaps_is_one_moment_and_several_are_kept_apart() {
        let all = bursts(&[
            ("a", 0, 10, Motion),
            ("b", 50, 60, Motion),
            ("c", 100, 110, Motion),
            ("a", 1_000, 1_010, Motion),
            ("b", 2_000, 2_010, Motion),
            ("c", 2_000, 2_010, Motion),
        ]);
        assert_eq!(all, [vec![0, 50, 100], vec![1_000], vec![2_000, 2_000]]);
    }

    #[test]
    fn a_hidden_kind_can_split_a_moment() {
        let events = [
            ("a", 0, 10, Person),
            ("b", 40, 50, Motion),
            ("a", 80, 90, Person),
        ];
        assert_eq!(group(&items_of(&events, &[true; 4])), vec![0..3]);
        let mut show = [true; 4];
        show[Motion.index()] = false;
        assert_eq!(group(&items_of(&events, &show)), [0..1, 1..2]);
    }

    #[test]
    fn an_event_still_running_ends_where_the_recorder_says_so_far() {
        // Listed without an end yet, or with one before its start.
        assert_eq!(
            bursts(&[("a", 0, 0, Motion), ("b", 45, 50, Motion)]),
            [[0, 45]]
        );
        assert_eq!(
            bursts(&[("a", 0, -100, Motion), ("b", 46, 50, Motion)]),
            [[0], [46]]
        );
        // Listed again, longer: now they are one.
        assert_eq!(
            bursts(&[("a", 0, 20, Motion), ("b", 46, 50, Motion)]),
            [[0, 46]]
        );
    }

    #[test]
    fn the_sample_burst_is_one_moment_with_one_or_more_cameras() {
        for n in 1..=3 {
            let mut all = HashMap::new();
            for (i, k) in ["a", "b", "c"].iter().take(n).enumerate() {
                all.insert(k.to_string(), demo_burst(T, i));
            }
            let items = list_items(&rows(&["a", "b", "c"]), (&all, &HashMap::new()), &[true; 4]);
            assert_eq!(group(&items), vec![0..n + 1]);
        }
    }

    #[test]
    fn a_reels_bar_is_filled_and_every_piece_can_be_clicked() {
        let items = items_of(
            &[
                ("a", 0, 1, Motion),
                ("b", 1, 3_000, Motion),
                ("c", 2, 32, Motion),
            ],
            &[true; 4],
        );
        for width in [300.0, 20.0] {
            let s = spans(&items, width);
            assert_eq!(s[0].0, 0.0);
            assert!((s[2].1 - width).abs() < 0.01);
            assert!(s.windows(2).all(|w| w[0].1 == w[1].0));
            let least = 14.0_f32.min(width / 3.0);
            assert!(s.iter().all(|(a, b)| b - a >= least - 0.01), "{s:?}");
        }
    }

    // ---- playing -------------------------------------------------------------------

    type Rows = Vec<(ChannelKey, String)>;
    type Move<'a> = &'a dyn Fn(&mut Playback, &Rows);

    /// A playback listing these events (times from `T`) on cameras that record all day.
    fn playing(events: &[(&str, i64, i64, Kind)]) -> (tokio::runtime::Runtime, Playback, Rows) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut pb = Playback::new(&vec![], rt.handle(), Arc::new(|| {}));
        let day = Day::from_local(T);
        pb.day = Some(day);
        list(&pb, day, events);
        (rt, pb, rows(&["a", "b", "c"]))
    }

    fn list(pb: &Playback, day: Day, events: &[(&str, i64, i64, Kind)]) {
        let mut all: HashMap<ChannelKey, Vec<Event>> = HashMap::new();
        for &(k, a, b, kind) in events {
            all.entry(k.into())
                .or_default()
                .push(ev(T + a, T + b, kind));
        }
        let long = |k: &str| {
            let r = demo_recording(day.start(), day.start() + 86_399);
            (k.to_string(), vec![r])
        };
        let mut s = pb.shared.lock().unwrap();
        s.events.insert(day, all);
        s.recordings
            .insert(day, HashMap::from(["a", "b", "c"].map(long)));
    }

    /// The last seek's picture has come: the next one isn't queued.
    fn loaded(pb: &mut Playback) {
        pb.seeking = None;
    }

    /// Start the `n`th newest burst.
    fn start(pb: &mut Playback, rows: &Rows, n: usize) {
        let items = pb.items(rows);
        let r = group(&items)[n].clone();
        loaded(pb);
        pb.play_moment(rows, &items[r]);
    }

    /// The tiles show `T + t`, in the grid.
    fn at(pb: &mut Playback, rows: &[(ChannelKey, String)], t: i64) -> bool {
        pb.settle(true);
        pb.report_position(Some(T + t), true);
        pb.run_reel(rows, None)
    }

    /// The camera being played and where from, as seconds from `T`.
    fn now(pb: &Playback) -> (&str, i64) {
        let reel = pb.reel.as_ref().expect("a reel");
        let Item { key, start, .. } = pb.selected.as_ref().expect("its event is selected");
        assert_eq!((key, *start), (&reel.current().key, reel.current().start));
        (key, pb.playhead - T)
    }

    const BURST: [(&str, i64, i64, Kind); 5] = [
        ("c", -500, -490, Motion),
        ("a", 0, 30, Motion),
        ("b", 10, 40, Person),
        ("a", 80, 90, Vehicle),
        ("b", 900, 910, Motion),
    ];

    #[test]
    fn a_reel_cuts_from_event_to_event_and_then_plays_on() {
        let (_rt, mut pb, rows) = playing(&BURST);
        start(&mut pb, &rows, 1);
        assert_eq!(now(&pb), ("a", -2));
        assert_eq!(pb.select_request.take().as_deref(), Some("a"));
        assert!(!at(&mut pb, &rows, 29));
        assert!(!at(&mut pb, &rows, 30));
        assert_eq!(now(&pb), ("a", -2));
        // b's overlaps: it plays after a's, from its own start.
        assert!(at(&mut pb, &rows, 31));
        assert_eq!(now(&pb), ("b", 8));
        assert_eq!(pb.follow.as_deref(), Some("b"));
        assert_eq!(pb.select_request.take().as_deref(), Some("b"));
        // While that seek loads nothing else happens.
        pb.report_position(Some(T + 99), true);
        assert!(!pb.run_reel(&rows, None));
        assert!(at(&mut pb, &rows, 41));
        assert_eq!(now(&pb), ("a", 78));
        // The last one: ordinary playback, without a seek.
        let generation = pb.generation;
        at(&mut pb, &rows, 91);
        assert!(!pb.in_reel());
        assert_eq!((pb.generation, pb.position()), (generation, T + 91));
    }

    #[test]
    fn running_into_the_next_event_needs_no_seek() {
        let (_rt, mut pb, rows) = playing(&[
            ("a", 0, 30, Motion),
            ("b", 32, 40, Motion),
            ("b", 35, 50, Person),
        ]);
        start(&mut pb, &rows, 0);
        let generation = pb.generation;
        at(&mut pb, &rows, 31);
        assert_eq!(pb.follow.as_deref(), Some("b"));
        // The same camera's next one is already on.
        at(&mut pb, &rows, 41);
        assert_eq!(pb.reel.as_ref().unwrap().at, 2);
        assert_eq!(pb.generation, generation);
    }

    #[test]
    fn a_camera_that_is_not_on_screen_needs_a_seek() {
        let (_rt, mut pb, rows) = playing(&[("a", 0, 30, Motion), ("b", 32, 40, Motion)]);
        start(&mut pb, &rows, 0);
        pb.settle(true);
        pb.report_position(Some(T + 31), true);
        let generation = pb.generation;
        assert!(pb.run_reel(&rows[..1], Some("a")));
        assert_eq!(pb.generation, generation + 1);
        assert_eq!(pb.select_request.as_deref(), Some("b"));
        // The app shows b alone now.
        assert!(!pb.run_reel(&rows[1..2], Some("b")));
        assert!(pb.in_reel());
    }

    #[test]
    fn footage_just_played_is_not_played_again() {
        let (_rt, mut pb, rows) = playing(&[
            ("a", 0, 60, Motion),
            ("a", 5, 30, Person),
            ("b", 10, 20, Motion),
        ]);
        start(&mut pb, &rows, 0);
        at(&mut pb, &rows, 61);
        assert_eq!(now(&pb), ("b", 8), "a's person was in a's motion");
        // But it can be picked, and what follows it plays.
        loaded(&mut pb);
        pb.jump_in_reel(1);
        assert_eq!(now(&pb), ("a", 3));
        at(&mut pb, &rows, 31);
        assert_eq!(now(&pb), ("b", 8));
        // After going back to the first, everything plays again.
        loaded(&mut pb);
        pb.jump_in_reel(0);
        at(&mut pb, &rows, 61);
        assert_eq!(now(&pb), ("b", 8));
    }

    #[test]
    fn pause_holds_the_event_and_speed_keeps_the_reel() {
        let (_rt, mut pb, rows) = playing(&BURST);
        start(&mut pb, &rows, 1);
        at(&mut pb, &rows, 20);
        pb.set_speed(4);
        assert!(pb.in_reel());
        at(&mut pb, &rows, 25);
        pb.set_paused(true);
        assert!(!pb.run_reel(&rows, None));
        assert!(!at(&mut pb, &rows, 31));
        pb.set_paused(false);
        assert!(pb.in_reel());
        assert!(at(&mut pb, &rows, 31));
        assert_eq!(now(&pb), ("b", 8));
    }

    #[test]
    fn anything_else_that_moves_playback_ends_the_reel() {
        let yesterday = Day::from_local(T).add_days(-1);
        let moves: [(&str, Move); 8] = [
            ("seek", &|pb, _| pb.seek(T + 500)),
            ("skip", &|pb, _| pb.skip(30)),
            ("timeline", &|pb, rows| pb.pick_time(rows, Some(0), T + 5)),
            ("event", &|pb, rows| {
                let it = pb.items(rows)[0].clone();
                pb.select(&it);
            }),
            ("day", &|pb, _| pb.pick_day(yesterday)),
            ("alert", &|pb, _| pb.open_at(T)),
            ("live and back", &|pb, _| pb.resume()),
            ("leave", &|pb, _| pb.leave_reel()),
        ];
        for (name, f) in moves {
            let (_rt, mut pb, rows) = playing(&BURST);
            start(&mut pb, &rows, 1);
            at(&mut pb, &rows, 5);
            f(&mut pb, &rows);
            assert!(!pb.in_reel(), "{name}");
            // And it stays ended: no cut when its event would have.
            at(&mut pb, &rows, 31);
            assert!(!pb.in_reel(), "{name}");
        }
        // Leaving keeps playing where it was.
        let (_rt, mut pb, rows) = playing(&BURST);
        start(&mut pb, &rows, 1);
        at(&mut pb, &rows, 5);
        let generation = pb.generation;
        pb.leave_reel();
        assert_eq!((pb.generation, pb.position()), (generation, T + 5));
    }

    #[test]
    fn a_reel_ends_when_its_camera_leaves_the_screen() {
        // Another page of the grid.
        let (_rt, mut pb, rows) = playing(&BURST);
        start(&mut pb, &rows, 1);
        pb.run_reel(&rows[2..], None);
        assert!(!pb.in_reel());
        // Shown alone: kept with every camera, until back in the grid.
        start(&mut pb, &rows, 1);
        pb.run_reel(&rows[..1], Some("a"));
        assert_eq!(pb.listed_rows(&rows[..1]), rows);
        at_alone(&mut pb, &rows[..1], "a", 31);
        assert_eq!(now(&pb), ("b", 8));
        pb.run_reel(&rows, None);
        assert!(!pb.in_reel());
        // Another camera picked to be shown alone.
        start(&mut pb, &rows, 1);
        pb.run_reel(&rows[1..2], Some("b"));
        assert!(!pb.in_reel());
    }

    fn at_alone(pb: &mut Playback, rows: &[(ChannelKey, String)], key: &str, t: i64) {
        pb.settle(true);
        pb.report_position(Some(T + t), true);
        pb.run_reel(rows, Some(key));
    }

    #[test]
    fn a_camera_taken_off_the_grid_leaves_the_moment() {
        let (_rt, mut pb, rows) = playing(&[
            ("a", 0, 30, Motion),
            ("b", 10, 40, Person),
            ("a", 70, 90, Vehicle),
        ]);
        start(&mut pb, &rows, 0);
        pb.run_reel(&rows[..1], None);
        assert_eq!(pb.reel.as_ref().unwrap().events.len(), 2);
        at(&mut pb, &rows[..1], 31);
        assert_eq!(now(&pb), ("a", 68));
    }

    #[test]
    fn hiding_a_kind_makes_the_moment_anew() {
        let (_rt, mut pb, rows) = playing(&BURST);
        start(&mut pb, &rows, 1);
        pb.show[Person.index()] = false;
        pb.run_reel(&rows, None);
        let starts = |pb: &Playback| -> Vec<i64> {
            let events = &pb.reel.as_ref().expect("a reel").events;
            events.iter().map(|e| e.start - T).collect()
        };
        // 50 s between a's two events: without b's they are no Moment.
        assert!(!pb.in_reel());
        pb.show = [true; 4];
        start(&mut pb, &rows, 1);
        pb.show[Vehicle.index()] = false;
        pb.run_reel(&rows, None);
        assert_eq!(starts(&pb), [0, 10]);
        // The kind that is playing: ordinary playback.
        pb.show[Motion.index()] = false;
        pb.run_reel(&rows, None);
        assert!(!pb.in_reel());
    }

    #[test]
    fn reloading_the_list_keeps_the_reel_and_takes_what_is_new() {
        let (_rt, mut pb, rows) = playing(&BURST);
        let day = Day::from_local(T);
        start(&mut pb, &rows, 1);
        pb.refresh();
        pb.run_reel(&rows, None);
        assert!(pb.in_reel(), "nothing is listed for a moment");
        list(
            &pb,
            day,
            &[
                ("a", 0, 35, Motion),
                ("b", 10, 40, Person),
                ("c", 50, 60, Motion),
            ],
        );
        pb.run_reel(&rows, None);
        assert_eq!(pb.reel.as_ref().unwrap().events.len(), 3);
        // The event playing went on longer.
        assert!(!at(&mut pb, &rows, 34));
        assert!(at(&mut pb, &rows, 36));
    }

    #[test]
    fn stepping_goes_through_a_moment_then_to_its_neighbours() {
        let (_rt, mut pb, rows) = playing(&[
            ("c", -900, -890, Motion),
            ("a", -500, -490, Motion),
            ("b", -480, -470, Motion),
            ("a", 0, 30, Motion),
            ("b", 10, 40, Person),
            ("b", 900, 910, Motion),
        ]);
        start(&mut pb, &rows, 1);
        loaded(&mut pb);
        pb.step_event(&rows, true);
        assert_eq!(now(&pb), ("b", 8));
        loaded(&mut pb);
        pb.step_event(&rows, false);
        assert_eq!(now(&pb), ("a", -2));
        // From the first: the Moment before, from its start.
        loaded(&mut pb);
        pb.step_event(&rows, false);
        assert_eq!(now(&pb), ("a", -502));
        loaded(&mut pb);
        pb.step_event(&rows, true);
        loaded(&mut pb);
        pb.step_event(&rows, true);
        assert_eq!(now(&pb), ("a", -2));
        // From the last: an event on its own plays on its own.
        loaded(&mut pb);
        pb.step_event(&rows, true);
        loaded(&mut pb);
        pb.step_event(&rows, true);
        assert!(!pb.in_reel());
        assert_eq!(pb.playhead, T + 898);
        // Nothing later; and back into the Moment.
        loaded(&mut pb);
        pb.step_event(&rows, true);
        assert_eq!(pb.notice.as_deref(), Some("No later events"));
        pb.step_event(&rows, false);
        assert_eq!(now(&pb), ("a", -2));
        // Left: its events one by one, without the reel, until out of it.
        loaded(&mut pb);
        pb.leave_reel();
        pb.step_event(&rows, true);
        assert!(!pb.in_reel());
        assert_eq!(pb.playhead, T + 8);
    }

    #[test]
    fn a_moment_over_midnight_plays_through_from_the_last_24_hours() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut pb = Playback::new(&vec![], rt.handle(), Arc::new(|| {}));
        pb.shared.lock().unwrap().offset = Some(0);
        let today = Day::from_local(crate::clock::now_local(0));
        let before = today.add_days(-1);
        let midnight = today.start() - T;
        pb.day = Some(today);
        list(&pb, before, &[("a", midnight - 30, midnight - 5, Motion)]);
        list(&pb, today, &[("b", midnight + 20, midnight + 40, Motion)]);
        let rows = rows(&["a", "b"]);
        start(&mut pb, &rows, 0);
        // The timeline goes back to the day before, the list doesn't.
        assert_eq!(now(&pb), ("a", midnight - 32));
        assert_eq!(pb.day, Some(before));
        assert_eq!(pb.list_days(), [today, before]);
        assert!(!at(&mut pb, &rows, midnight - 6));
        assert_eq!(pb.reel.as_ref().unwrap().events.len(), 2);
        assert!(at(&mut pb, &rows, midnight - 4));
        assert_eq!(now(&pb), ("b", midnight + 18));
        assert_eq!(pb.day, Some(today));
    }

    #[test]
    fn the_list_shows_a_moment_as_one_row_until_opened() {
        let (_rt, mut pb, rows) = playing(&BURST);
        let items = pb.items(&rows);
        let event = |item, inside| Row::Event { item, inside };
        let closed = [event(0, false), Row::Moment(1..4), event(4, false)];
        let list = pb.list_of(&items);
        assert_eq!(list, closed);
        assert_eq!(row_of(&list, 2), Some(1));
        assert_eq!(row_of(&list, 4), Some(2));
        pb.toggle_open(&items[1..4]);
        let list = pb.list_of(&items);
        assert_eq!(list[1], Row::Moment(1..4));
        assert_eq!(list[2..5], [1, 2, 3].map(|i| event(i, true)));
        assert_eq!(row_of(&list, 2), Some(3));
        pb.toggle_open(&items[1..4]);
        assert_eq!(pb.list_of(&items), closed);
    }
}

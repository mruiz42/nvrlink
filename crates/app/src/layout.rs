//! Live-view layouts: grid presets (including uneven "1 big + N" patterns) and the
//! arrangement of cameras into slots across pages.

use std::collections::HashMap;

use bc::bc_protocol::StreamKind;
use eframe::egui::{Rect, pos2, vec2};
use serde::{Deserialize, Serialize};

use crate::settings::Resolution;

/// Stable identifier of a camera channel, e.g. `"192.0.2.10:9000/ch3"`.
pub type ChannelKey = String;

/// A grid pattern. `big` lists square tiles `(x, y, size)` in grid units; every remaining
/// unit cell becomes a 1×1 tile. Slot order: big tiles first, then the rest row by row.
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub cols: u8,
    pub rows: u8,
    big: &'static [(u8, u8, u8)],
}

/// A tile's position in grid units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub x: u8,
    pub y: u8,
    pub w: u8,
    pub h: u8,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "1",
        label: "Single",
        cols: 1,
        rows: 1,
        big: &[],
    },
    Preset {
        id: "4",
        label: "2 × 2",
        cols: 2,
        rows: 2,
        big: &[],
    },
    Preset {
        id: "6",
        label: "1 large + 5",
        cols: 3,
        rows: 3,
        big: &[(0, 0, 2)],
    },
    Preset {
        id: "8",
        label: "1 large + 7",
        cols: 4,
        rows: 4,
        big: &[(0, 0, 3)],
    },
    Preset {
        id: "9",
        label: "3 × 3",
        cols: 3,
        rows: 3,
        big: &[],
    },
    Preset {
        id: "10",
        label: "2 large + 8",
        cols: 4,
        rows: 4,
        big: &[(0, 0, 2), (2, 0, 2)],
    },
    Preset {
        id: "13",
        label: "1 large centre + 12",
        cols: 4,
        rows: 4,
        big: &[(1, 1, 2)],
    },
    Preset {
        id: "16",
        label: "4 × 4",
        cols: 4,
        rows: 4,
        big: &[],
    },
    Preset {
        id: "25",
        label: "5 × 5",
        cols: 5,
        rows: 5,
        big: &[],
    },
];

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// Smallest sensible preset that fits `n` cameras on one page.
pub fn default_preset_for(n: usize) -> &'static Preset {
    let id = match n {
        0 | 1 => "1",
        2..=4 => "4",
        5 | 6 => "6",
        7..=9 => "9",
        _ => "16",
    };
    preset(id).unwrap()
}

impl Preset {
    /// Per slot on a page: is this a "big" tile (larger than one grid unit, or the only
    /// tile)? Auto resolution gives big tiles the main stream.
    pub fn big_cells(&self) -> Vec<bool> {
        let cells = self.cells();
        let single = cells.len() == 1;
        cells.iter().map(|c| single || c.w > 1).collect()
    }

    pub fn cells(&self) -> Vec<Cell> {
        let mut covered = vec![false; self.cols as usize * self.rows as usize];
        let mut out = Vec::new();
        for &(x, y, s) in self.big {
            for dy in 0..s {
                for dx in 0..s {
                    covered[(y + dy) as usize * self.cols as usize + (x + dx) as usize] = true;
                }
            }
            out.push(Cell { x, y, w: s, h: s });
        }
        for y in 0..self.rows {
            for x in 0..self.cols {
                if !covered[y as usize * self.cols as usize + x as usize] {
                    out.push(Cell { x, y, w: 1, h: 1 });
                }
            }
        }
        out
    }

    /// Number of slots on one page.
    pub fn len(&self) -> usize {
        let big_area: usize = self
            .big
            .iter()
            .map(|&(_, _, s)| s as usize * s as usize)
            .sum();
        self.cols as usize * self.rows as usize - big_area + self.big.len()
    }

    /// Screen rects of every slot inside `area`, with `gap` pixels between tiles.
    pub fn cell_rects(&self, area: Rect, gap: f32) -> Vec<Rect> {
        let (cols, rows) = (self.cols as f32, self.rows as f32);
        let uw = (area.width() - gap * (cols - 1.0)) / cols;
        let uh = (area.height() - gap * (rows - 1.0)) / rows;
        self.cells()
            .into_iter()
            .map(|c| {
                let min = pos2(
                    area.min.x + c.x as f32 * (uw + gap),
                    area.min.y + c.y as f32 * (uh + gap),
                );
                let size = vec2(
                    c.w as f32 * uw + (c.w as f32 - 1.0) * gap,
                    c.h as f32 * uh + (c.h as f32 - 1.0) * gap,
                );
                Rect::from_min_size(min, size)
            })
            .collect()
    }
}

/// Which camera sits in which slot. One global slot list spans all pages: page `p` shows
/// `slots[p * per_page .. (p + 1) * per_page]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arrangement {
    pub preset: String,
    pub slots: Vec<Option<ChannelKey>>,
    /// Page of the chosen layout (a grid page: kept as is while a camera is focused,
    /// so compare it with `grid_page_count`, not `page_count`).
    pub page: usize,
    /// Cameras pinned to one stream regardless of the resolution setting.
    #[serde(default)]
    pub pins: HashMap<ChannelKey, Pin>,
    /// While in playback: the live layout to return to.
    #[serde(default)]
    pub live_preset: Option<String>,
    /// One camera shown alone, full size (after clicking one of its events). Overrides
    /// the preset and page without changing them; never saved.
    #[serde(skip)]
    pub focus: Option<ChannelKey>,
    /// The camera clicked last in the grid (outlined; its sound plays). Never saved.
    #[serde(skip)]
    selected: Option<ChannelKey>,
}

/// A camera's stream, pinned from the tile's menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pin {
    Hd,
    Sd,
}

/// The stream a tile plays: a pin wins; otherwise the resolution setting decides, with
/// `Auto` giving big tiles the main (HD) stream and small ones the sub stream.
pub fn pick_stream(mode: Resolution, pin: Option<Pin>, big: bool) -> StreamKind {
    match (pin, mode) {
        (Some(Pin::Hd), _) => StreamKind::Main,
        (Some(Pin::Sd), _) => StreamKind::Sub,
        (None, Resolution::AllMain) => StreamKind::Main,
        (None, Resolution::AllSub) => StreamKind::Sub,
        (None, Resolution::Auto) if big => StreamKind::Main,
        (None, Resolution::Auto) => StreamKind::Sub,
    }
}

impl Arrangement {
    /// Default: the smallest preset that fits everything, cameras in channel order.
    pub fn new(keys: &[ChannelKey]) -> Self {
        Self {
            preset: default_preset_for(keys.len()).id.to_owned(),
            slots: keys.iter().cloned().map(Some).collect(),
            page: 0,
            pins: HashMap::new(),
            live_preset: None,
            focus: None,
            selected: None,
        }
    }

    /// Select `key`. The selection sticks (its sound keeps playing) until another camera
    /// is selected.
    pub fn select(&mut self, key: &str) {
        self.selected = Some(key.to_owned());
    }

    /// The selected camera: the one shown alone, else the one clicked last, if it is
    /// still placed.
    pub fn selected(&self) -> Option<&str> {
        if let Some(s) = self.focused_slot() {
            return self.slots[s].as_deref();
        }
        self.selected
            .as_deref()
            .filter(|k| self.slot_of(k).is_some())
    }

    /// The layout on screen: 1×1 while a camera is focused, else the chosen preset.
    pub fn preset(&self) -> &'static Preset {
        if self.focused_slot().is_some() {
            return &PRESETS[0];
        }
        preset(&self.preset).unwrap_or(&PRESETS[1])
    }

    /// Slot of the focused camera, if one is focused and still placed.
    fn focused_slot(&self) -> Option<usize> {
        self.focus.as_deref().and_then(|k| self.slot_of(k))
    }

    pub fn is_focused(&self) -> bool {
        self.focused_slot().is_some()
    }

    /// Show `key` alone (if it is placed). It stays selected back in the grid.
    pub fn focus_on(&mut self, key: &str) {
        if self.slot_of(key).is_some() {
            self.focus = Some(key.to_owned());
            self.selected = Some(key.to_owned());
        }
    }

    /// Back to the grid, on the page holding the camera that was focused.
    pub fn unfocus(&mut self) {
        let slot = self.focused_slot();
        self.focus = None;
        if let Some(s) = slot {
            self.page = s / self.per_page();
        }
    }

    pub fn per_page(&self) -> usize {
        self.preset().len()
    }

    pub fn page_count(&self) -> usize {
        if self.is_focused() {
            return 1;
        }
        self.grid_page_count()
    }

    /// Tiles per page of the chosen layout, ignoring any focus.
    pub fn grid_per_page(&self) -> usize {
        preset(&self.preset).unwrap_or(&PRESETS[1]).len()
    }

    /// Pages of the chosen layout, ignoring any focus.
    pub fn grid_page_count(&self) -> usize {
        let used = self
            .slots
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |i| i + 1);
        used.div_ceil(self.grid_per_page()).max(1)
    }

    /// Global slot index of the `i`-th tile on the current page.
    pub fn slot_index(&self, i: usize) -> usize {
        if let Some(s) = self.focused_slot() {
            return s;
        }
        self.page * self.per_page() + i
    }

    pub fn get(&self, slot: usize) -> Option<&ChannelKey> {
        self.slots.get(slot).and_then(Option::as_ref)
    }

    /// Cameras on the current page, in slot order (`None` = empty slot).
    pub fn visible(&self) -> Vec<Option<ChannelKey>> {
        (0..self.per_page())
            .map(|i| self.get(self.slot_index(i)).cloned())
            .collect()
    }

    pub fn slot_of(&self, key: &str) -> Option<usize> {
        self.slots.iter().position(|s| s.as_deref() == Some(key))
    }

    fn ensure_len(&mut self, len: usize) {
        if self.slots.len() < len {
            self.slots.resize(len, None);
        }
    }

    fn trim(&mut self) {
        while self.slots.last().is_some_and(Option::is_none) {
            self.slots.pop();
        }
        // A focused camera taken off the layout ends the focus.
        if self.focus.is_some() && self.focused_slot().is_none() {
            self.focus = None;
        }
        // The grid's page stays valid underneath a focus too.
        self.page = self.page.min(self.grid_page_count() - 1);
    }

    pub fn swap(&mut self, a: usize, b: usize) {
        self.ensure_len(a.max(b) + 1);
        self.slots.swap(a, b);
        self.trim();
    }

    /// Put `key` into `slot`. If it is already in another slot the two swap; otherwise a
    /// camera displaced from `slot` moves to the first empty slot, so nothing is lost.
    pub fn place(&mut self, key: &str, slot: usize) {
        if let Some(from) = self.slot_of(key) {
            self.swap(from, slot);
            return;
        }
        self.ensure_len(slot + 1);
        let displaced = self.slots[slot].replace(key.to_owned());
        if let Some(d) = displaced {
            match self.slots.iter().position(Option::is_none) {
                Some(free) => self.slots[free] = Some(d),
                None => self.slots.push(Some(d)),
            }
        }
        self.trim();
    }

    /// Put `key` (not placed yet) into the first empty slot, else after the last one.
    /// Returns its slot; a camera already placed keeps its own.
    pub fn place_first_free(&mut self, key: &str) -> usize {
        if let Some(s) = self.slot_of(key) {
            return s;
        }
        let slot = self
            .slots
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.slots.len());
        self.ensure_len(slot + 1);
        self.slots[slot] = Some(key.to_owned());
        slot
    }

    /// Select `key` and turn to the page it is on (if it is placed). Shown alone, the
    /// single view switches to it instead.
    pub fn select_and_show(&mut self, key: &str) {
        let Some(slot) = self.slot_of(key) else {
            return;
        };
        if self.is_focused() {
            self.focus_on(key);
            return;
        }
        self.selected = Some(key.to_owned());
        self.page = slot / self.grid_per_page();
    }

    pub fn remove(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot) {
            *s = None;
        }
        self.trim();
    }

    /// Switch preset, keeping the camera order. Stays on the page that contains the first
    /// camera that was visible before.
    pub fn set_preset(&mut self, id: &str) {
        let Some(p) = preset(id) else { return };
        // Picking a layout ends any focus, keeping the focused camera on screen.
        let first_visible = self.slot_index(0);
        self.focus = None;
        self.preset = p.id.to_owned();
        self.page = first_visible / self.per_page();
        self.trim();
    }

    /// Switch to playback, remembering the live layout. Playback always opens on one
    /// camera, the one being watched (see [`Arrangement::watched`]): every playback tile
    /// is a separate session the recorder reads from disk, and many at once (above all
    /// faster than 1x) overload it. More is one click away in the toolbar. That camera
    /// becomes the selected one, so its sound and outline carry over.
    pub fn enter_playback(&mut self) {
        if self.live_preset.is_none() {
            // A page without cameras (the last one, say): better another page's camera
            // than an empty tile.
            let watched = self
                .watched()
                .or_else(|| self.selected().and_then(|k| self.slot_of(k)))
                .or_else(|| self.slots.iter().position(Option::is_some));
            self.live_preset = Some(self.preset.clone());
            self.set_preset("1");
            self.page = watched.unwrap_or(0);
            if let Some(k) = watched.and_then(|s| self.get(s)).cloned() {
                self.selected = Some(k);
            }
            self.trim();
        }
    }

    /// Slot of the camera being watched: in single view (one camera shown alone, or a
    /// one-tile layout) the one on screen; in a grid the highlighted one if it is on this
    /// page, else the first camera on this page. None when the page is empty.
    fn watched(&self) -> Option<usize> {
        let on_page: Vec<usize> = (0..self.per_page())
            .map(|i| self.slot_index(i))
            .filter(|&s| self.get(s).is_some())
            .collect();
        if self.per_page() > 1
            && let Some(s) = self.selected().and_then(|k| self.slot_of(k))
            && on_page.contains(&s)
        {
            return Some(s);
        }
        on_page.first().copied()
    }

    /// Back to the live layout.
    pub fn leave_playback(&mut self) {
        self.unfocus();
        if let Some(live) = self.live_preset.take() {
            self.set_preset(&live);
        }
    }

    pub fn next_page(&mut self) {
        if self.is_focused() {
            return self.unfocus();
        }
        self.page = (self.page + 1) % self.page_count();
    }

    pub fn prev_page(&mut self) {
        if self.is_focused() {
            return self.unfocus();
        }
        let n = self.page_count();
        self.page = (self.page + n - 1) % n;
    }

    /// Make the arrangement match the cameras that exist now: unknown or duplicate keys are
    /// cleared, new cameras fill empty slots (then new pages).
    pub fn reconcile(&mut self, known: &[ChannelKey]) {
        let mut seen = std::collections::HashSet::new();
        for s in &mut self.slots {
            if let Some(k) = s
                && (!known.contains(k) || !seen.insert(k.clone()))
            {
                *s = None;
            }
        }
        for k in known {
            if !seen.contains(k) {
                match self.slots.iter().position(Option::is_none) {
                    Some(free) => self.slots[free] = Some(k.clone()),
                    None => self.slots.push(Some(k.clone())),
                }
            }
        }
        if preset(&self.preset).is_none() {
            self.preset = default_preset_for(known.len()).id.to_owned();
        }
        self.trim();
    }

    /// [`Arrangement::reconcile`] for one device's cameras (keys starting with `prefix`),
    /// leaving every other device's alone: devices connect one by one, and one that is
    /// slow or offline keeps its places.
    pub fn reconcile_device(&mut self, prefix: &str, known: &[ChannelKey]) {
        // The first cameras of a new layout: pick a grid that fits them.
        let first = self.slots.iter().all(Option::is_none);
        let mut seen = std::collections::HashSet::new();
        for s in &mut self.slots {
            if let Some(k) = s
                && k.starts_with(prefix)
                && (!known.contains(k) || !seen.insert(k.clone()))
            {
                *s = None;
            }
        }
        for k in known {
            if !seen.contains(k) {
                match self.slots.iter().position(Option::is_none) {
                    Some(free) => self.slots[free] = Some(k.clone()),
                    None => self.slots.push(Some(k.clone())),
                }
            }
        }
        if first || preset(&self.preset).is_none() {
            let cameras = self.slots.iter().flatten().count();
            self.preset = default_preset_for(cameras).id.to_owned();
        }
        self.trim();
    }

    /// Forget one device's cameras (its keys start with `prefix`).
    pub fn remove_device(&mut self, prefix: &str) {
        for s in &mut self.slots {
            if s.as_ref().is_some_and(|k| k.starts_with(prefix)) {
                *s = None;
            }
        }
        self.pins.retain(|k, _| !k.starts_with(prefix));
        self.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_reconcile_on_their_own() {
        let mut a = Arrangement::new(&["a/ch0".to_owned(), "a/ch1".to_owned()]);
        a.slots.push(Some("b/ch0".to_owned()));
        // Device b connects with two cameras; a's are untouched.
        a.reconcile_device("b/", &["b/ch0".to_owned(), "b/ch1".to_owned()]);
        let all: Vec<_> = a.slots.iter().flatten().cloned().collect();
        assert!(all.contains(&"a/ch0".to_owned()) && all.contains(&"a/ch1".to_owned()));
        assert!(all.contains(&"b/ch1".to_owned()));
        assert_eq!(all.iter().filter(|k| *k == "b/ch0").count(), 1);
        // Device a now has only one camera: only its gone camera is cleared.
        a.reconcile_device("a/", &["a/ch0".to_owned()]);
        let all: Vec<_> = a.slots.iter().flatten().cloned().collect();
        assert!(!all.contains(&"a/ch1".to_owned()));
        assert!(all.contains(&"b/ch0".to_owned()));
        a.remove_device("b/");
        assert!(a.slots.iter().flatten().all(|k| k.starts_with("a/")));
    }

    #[test]
    fn selection_follows_clicks_focus_and_removal() {
        let k = keys(3);
        let mut a = Arrangement::new(&k);
        assert_eq!(a.selected(), None);
        a.select(&k[1]);
        assert_eq!(a.selected(), Some(k[1].as_str()));
        // Clicking another camera moves the selection; clicking it again keeps it.
        a.select(&k[2]);
        assert_eq!(a.selected(), Some(k[2].as_str()));
        a.select(&k[2]);
        assert_eq!(a.selected(), Some(k[2].as_str()));
        // The camera shown alone is selected, and stays selected back in the grid.
        a.select(&k[1]);
        a.focus_on(&k[0]);
        assert_eq!(a.selected(), Some(k[0].as_str()));
        a.unfocus();
        assert_eq!(a.selected(), Some(k[0].as_str()));
        a.select(&k[1]);
        // A camera taken out of the layout is no longer selected.
        let s = a.slot_of(&k[1]).unwrap();
        a.slots[s] = None;
        assert_eq!(a.selected(), None);
    }

    #[test]
    fn playback_keeps_its_own_layout() {
        let mut a = Arrangement::new(&keys(7));
        a.set_preset("9");
        a.enter_playback();
        assert_eq!(a.preset, "1", "playback opens on one camera");
        assert_eq!(a.page_count(), 7);
        a.set_preset("4");
        a.leave_playback();
        assert_eq!(a.preset, "9", "live layout restored");
        a.enter_playback();
        assert_eq!(
            a.preset, "1",
            "always one camera, whatever was used last time"
        );
        // Entering twice must not overwrite the saved live layout.
        a.enter_playback();
        a.leave_playback();
        assert_eq!(a.preset, "9");
    }

    #[test]
    fn focus_shows_one_camera_without_changing_the_layout() {
        let mut a = Arrangement::new(&keys(7));
        a.enter_playback();
        a.set_preset("4"); // 2x2, two pages
        a.focus_on("c5");
        assert!(a.is_focused());
        assert_eq!(a.preset().id, "1");
        assert_eq!(a.visible(), vec![Some("c5".to_owned())]);
        assert_eq!(a.page_count(), 1);
        assert_eq!(a.preset, "4", "the saved layout is untouched");
        // Back to the grid, on the page that holds the camera.
        a.unfocus();
        assert!(!a.is_focused());
        assert_eq!(a.preset().id, "4");
        assert_eq!(a.page, 1);
    }

    #[test]
    fn focus_ends_with_a_layout_pick_paging_or_leaving_playback() {
        let mut a = Arrangement::new(&keys(7));
        a.enter_playback();
        a.focus_on("c6");
        a.set_preset("9");
        assert!(!a.is_focused());
        assert!(a.visible().contains(&Some("c6".to_owned())));

        a.focus_on("c2");
        a.next_page();
        assert!(!a.is_focused(), "→ returns to the grid");

        a.focus_on("c2");
        a.leave_playback();
        assert!(!a.is_focused());
    }

    #[test]
    fn focus_ignores_unplaced_cameras_and_ends_when_removed() {
        let mut a = Arrangement::new(&keys(3));
        a.focus_on("nope");
        assert!(!a.is_focused());
        a.focus_on("c1");
        let slot = a.slot_of("c1").unwrap();
        a.remove(slot);
        assert!(!a.is_focused());
        assert_eq!(a.focus, None);
    }

    #[test]
    fn focus_keeps_the_grid_page_underneath() {
        let mut a = Arrangement::new(&keys(7));
        a.enter_playback();
        a.set_preset("4");
        a.next_page(); // page 1 of the 2x2
        a.focus_on("c6");
        // Removing another camera while focused must not reset the grid's page.
        let slot = a.slot_of("c0").unwrap();
        a.remove(slot);
        assert!(a.is_focused());
        assert_eq!(a.page, 1);
        assert_eq!(a.grid_per_page(), 4);
        assert_eq!(a.grid_page_count(), 2);
    }

    #[test]
    fn focus_is_never_saved() {
        let mut a = Arrangement::new(&keys(2));
        a.focus_on("c1");
        let json = serde_json::to_string(&a).unwrap();
        assert!(!json.contains("focus"));
    }

    #[test]
    fn playback_opens_on_the_selected_camera() {
        let mut a = Arrangement::new(&keys(7));
        a.set_preset("9");
        a.select("c4");
        a.enter_playback();
        assert_eq!(a.visible(), vec![Some("c4".to_owned())]);
        let mut b = Arrangement::new(&keys(7));
        b.enter_playback();
        assert_eq!(
            b.visible(),
            vec![Some("c0".to_owned())],
            "none selected: the first"
        );
    }

    #[test]
    fn playback_opens_on_the_highlighted_camera_of_this_page() {
        let mut a = Arrangement::new(&keys(7));
        a.set_preset("4"); // 2x2: c0..c3 on page 0, c4..c6 on page 1
        a.select("c1");
        a.next_page();
        a.enter_playback();
        assert_eq!(
            a.visible(),
            vec![Some("c4".to_owned())],
            "highlight on another page: the first camera of this page"
        );
        assert_eq!(a.selected(), Some("c4"), "it becomes the selected one");
        let mut b = Arrangement::new(&keys(7));
        b.set_preset("4");
        b.next_page();
        b.select("c6");
        b.enter_playback();
        assert_eq!(b.visible(), vec![Some("c6".to_owned())]);
    }

    #[test]
    fn playback_from_a_page_without_cameras_opens_on_one_that_has_video() {
        // 2x2, two cameras on page 1 and none on page 0, which is showing.
        let empty_page = || {
            let mut a = Arrangement::new(&keys(6));
            a.set_preset("4");
            for slot in 0..4 {
                a.remove(slot);
            }
            a.page = 0;
            assert!(a.visible().iter().all(Option::is_none));
            a
        };
        let mut a = empty_page();
        a.enter_playback();
        assert_eq!(a.visible(), vec![Some("c4".to_owned())], "the first one");
        let mut b = empty_page();
        b.select("c5");
        b.enter_playback();
        assert_eq!(b.visible(), vec![Some("c5".to_owned())], "the selected one");
    }

    #[test]
    fn playback_from_single_view_opens_the_camera_on_screen() {
        // A one-tile layout, paged to c3, after clicking c1 earlier.
        let mut a = Arrangement::new(&keys(7));
        a.set_preset("1");
        a.select("c1");
        a.page = 3;
        a.enter_playback();
        assert_eq!(a.visible(), vec![Some("c3".to_owned())]);
        assert_eq!(a.selected(), Some("c3"));
        // One camera shown alone from a grid (double click), with another highlighted.
        let mut b = Arrangement::new(&keys(7));
        b.set_preset("9");
        b.focus_on("c5");
        b.select("c2");
        b.enter_playback();
        assert_eq!(b.visible(), vec![Some("c5".to_owned())]);
        assert_eq!(b.selected(), Some("c5"));
    }

    #[test]
    fn old_saves_with_a_playback_layout_still_load() {
        let a: Arrangement =
            serde_json::from_str(r#"{"preset":"9","slots":["c0"],"page":0,"playback_preset":"4"}"#)
                .unwrap();
        assert_eq!(a.preset, "9");
        assert_eq!(a.live_preset, None);
    }

    fn keys(n: usize) -> Vec<ChannelKey> {
        (0..n).map(|i| format!("c{i}")).collect()
    }

    #[test]
    fn every_preset_tiles_its_grid_exactly() {
        for p in PRESETS {
            let mut hits = vec![0u8; p.cols as usize * p.rows as usize];
            for c in p.cells() {
                assert!(
                    c.x + c.w <= p.cols && c.y + c.h <= p.rows,
                    "{} out of bounds",
                    p.id
                );
                for y in c.y..c.y + c.h {
                    for x in c.x..c.x + c.w {
                        hits[y as usize * p.cols as usize + x as usize] += 1;
                    }
                }
            }
            assert!(
                hits.iter().all(|&h| h == 1),
                "preset {} overlaps or leaves gaps",
                p.id
            );
            assert_eq!(p.cells().len(), p.len(), "preset {}", p.id);
            assert_eq!(
                p.id.parse::<usize>().unwrap(),
                p.len(),
                "preset id should equal its slot count"
            );
        }
    }

    #[test]
    fn cell_rects_with_gaps() {
        let p = preset("6").unwrap();
        let r = p.cell_rects(Rect::from_min_size(pos2(0.0, 0.0), vec2(302.0, 302.0)), 1.0);
        // 3 columns of 100 px with 1 px gaps; the big tile spans 2 units + 1 gap.
        assert_eq!(
            r[0],
            Rect::from_min_size(pos2(0.0, 0.0), vec2(201.0, 201.0))
        );
        assert_eq!(
            r[1],
            Rect::from_min_size(pos2(202.0, 0.0), vec2(100.0, 100.0))
        );
        assert_eq!(
            r[5],
            Rect::from_min_size(pos2(202.0, 202.0), vec2(100.0, 100.0))
        );
    }

    #[test]
    fn default_and_pages() {
        let mut a = Arrangement::new(&keys(7));
        assert_eq!(a.preset, "9");
        assert_eq!(a.page_count(), 1);
        a.set_preset("4");
        assert_eq!(a.page_count(), 2);
        a.next_page();
        assert_eq!(
            a.visible(),
            vec![
                Some("c4".into()),
                Some("c5".into()),
                Some("c6".into()),
                None
            ]
        );
        a.next_page();
        assert_eq!(a.page, 0, "pages wrap around");
        a.prev_page();
        assert_eq!(a.page, 1);
    }

    #[test]
    fn set_preset_keeps_first_visible_camera_on_screen() {
        let mut a = Arrangement::new(&keys(7));
        a.set_preset("1");
        a.page = 5; // showing c5
        a.set_preset("4");
        assert_eq!(a.page, 1);
        assert!(a.visible().contains(&Some("c5".into())));
    }

    #[test]
    fn swap_and_place() {
        let mut a = Arrangement::new(&keys(3));
        a.swap(0, 2);
        assert_eq!(
            a.slots,
            vec![Some("c2".into()), Some("c1".into()), Some("c0".into())]
        );
        // Placing a camera that is already in the layout swaps it.
        a.place("c0", 0);
        assert_eq!(
            a.slots,
            vec![Some("c0".into()), Some("c1".into()), Some("c2".into())]
        );
        // Into an empty slot further away (another page).
        a.place("c1", 9);
        assert_eq!(a.slot_of("c1"), Some(9));
        assert_eq!(a.slots[1], None);
        // Placing a new camera onto an occupied slot moves the old one to the first gap.
        a.place("new", 0);
        assert_eq!(a.get(0).map(String::as_str), Some("new"));
        assert_eq!(a.get(1).map(String::as_str), Some("c0"));
    }

    #[test]
    fn remove_trims_and_clamps_page() {
        let mut a = Arrangement::new(&keys(5));
        a.set_preset("4");
        a.next_page();
        a.remove(4);
        assert_eq!(a.slots.len(), 4);
        assert_eq!(a.page, 0, "the empty last page disappears");
    }

    #[test]
    fn place_first_free_fills_a_hole_else_appends() {
        let keys: Vec<ChannelKey> = ["a", "b", "c"].map(String::from).to_vec();
        let mut a = Arrangement::new(&keys);
        a.remove(1);
        assert_eq!(a.place_first_free("d"), 1);
        assert_eq!(a.place_first_free("e"), 3);
        assert_eq!(a.place_first_free("a"), 0, "a placed camera keeps its slot");
        assert_eq!(a.slot_of("e"), Some(3));
    }

    #[test]
    fn select_and_show_turns_to_the_cameras_page() {
        let keys: Vec<ChannelKey> = (0..10).map(|i| format!("k{i}")).collect();
        let mut a = Arrangement::new(&keys);
        a.set_preset("4");
        a.select_and_show("k9");
        assert_eq!(a.selected(), Some("k9"));
        assert_eq!(a.page, 2);
        a.select_and_show("nope");
        assert_eq!(
            a.selected(),
            Some("k9"),
            "an unplaced camera changes nothing"
        );
        // Shown alone: the single view switches camera.
        a.focus_on("k1");
        a.select_and_show("k5");
        assert!(a.is_focused());
        assert_eq!(a.focus.as_deref(), Some("k5"));
    }

    #[test]
    fn reconcile_drops_unknown_and_adds_new() {
        let mut a = Arrangement::new(&keys(3));
        a.slots.push(Some("c0".into())); // duplicate
        a.reconcile(&["c0".into(), "c2".into(), "c9".into()]);
        assert_eq!(
            a.slots,
            vec![Some("c0".into()), Some("c9".into()), Some("c2".into())]
        );
    }

    #[test]
    fn reconcile_repairs_unknown_preset() {
        let mut a = Arrangement::new(&keys(2));
        a.preset = "999".into();
        a.reconcile(&keys(2));
        assert_eq!(a.preset, "4");
    }

    #[test]
    fn serde_round_trip() {
        let mut a = Arrangement::new(&keys(7));
        a.set_preset("6");
        a.swap(0, 3);
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<Arrangement>(&json).unwrap(), a);
    }

    #[test]
    fn big_cells_per_preset() {
        let big = |id: &str| preset(id).unwrap().big_cells();
        assert_eq!(big("1"), vec![true]);
        assert!(big("4").iter().all(|b| !b)); // 2×2: all equal, all small
        assert_eq!(big("6").iter().filter(|b| **b).count(), 1); // 1 big + 5
        assert!(big("6")[0]);
        assert_eq!(big("10").iter().filter(|b| **b).count(), 2); // 2 big + 8
        assert_eq!(big("13").iter().filter(|b| **b).count(), 1);
        assert!(big("16").iter().all(|b| !b));
    }

    #[test]
    fn stream_choice() {
        use Resolution::*;
        assert_eq!(pick_stream(Auto, None, true), StreamKind::Main);
        assert_eq!(pick_stream(Auto, None, false), StreamKind::Sub);
        assert_eq!(pick_stream(AllSub, None, true), StreamKind::Sub);
        assert_eq!(pick_stream(AllMain, None, false), StreamKind::Main);
        assert_eq!(pick_stream(AllSub, Some(Pin::Hd), false), StreamKind::Main);
        assert_eq!(pick_stream(AllMain, Some(Pin::Sd), true), StreamKind::Sub);
    }

    #[test]
    fn arrangements_saved_before_pins_still_load() {
        let old = r#"{"preset":"4","slots":["c0",null],"page":0}"#;
        let a: Arrangement = serde_json::from_str(old).unwrap();
        assert!(a.pins.is_empty());
        assert_eq!(a.slots.len(), 2);
    }
}

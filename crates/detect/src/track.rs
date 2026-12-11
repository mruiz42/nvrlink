//! Object tracker for the check pipeline: links detections across a few frames so that a
//! box which really moves (or grows or shrinks, i.e. approaches or leaves) can be told from
//! one that sits still and merely flickers.
//!
//! Pure and deterministic: no clocks, no randomness, no I/O. Frames are processed in order;
//! each new box continues the best-matching recent track of the same label or starts a new one.

use crate::Label;
use crate::post::iou;

/// One labelled box seen in one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Obs {
    pub label: Label,
    pub score: f32,
    /// Normalised `[x0, y0, x1, y1]`.
    pub bbox: [f32; 4],
}

/// How tracks are linked and when a track counts as moving.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackParams {
    /// IoU at or above which a box continues a track.
    pub min_iou: f32,
    /// Otherwise a box continues a track if its centre is within `max_dist` times the track's
    /// last box height. Catches fast movers whose boxes no longer overlap.
    pub max_dist: f32,
    /// Frames a track may miss and still be continued.
    pub max_gap: usize,
    /// Box heights the centre must move (from the first member) to count as moving.
    pub min_shift: f32,
    /// `|h / h0 - 1|` that counts as approaching or leaving.
    pub min_growth: f32,
}

impl TrackParams {
    /// Low sensitivity: needs a large shift to count as moving.
    pub const LOW: Self = Self::with_shift(0.5);
    /// Default sensitivity.
    pub const NORMAL: Self = Self::with_shift(0.3);
    /// High sensitivity: small shifts count as moving.
    pub const HIGH: Self = Self::with_shift(0.15);

    const fn with_shift(min_shift: f32) -> Self {
        Self {
            min_iou: 0.2,
            max_dist: 1.5,
            max_gap: 1,
            min_shift,
            min_growth: 0.25,
        }
    }
}

/// One object followed across frames.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// Counts up from 1 in creation order.
    pub id: u32,
    pub label: Label,
    /// `(frame, index in that frame)`, in frame order.
    pub members: Vec<(usize, usize)>,
    /// Largest distance of any member's centre from the first member's centre, in units of
    /// the first member's height. 0 for a single member.
    pub shift: f32,
    /// Largest `|h_i / h_0 - 1|` over the members. 0 for a single member.
    pub growth: f32,
}

impl Track {
    /// True if the track has at least two members and moved or changed size enough.
    ///
    /// A single sighting can't show movement, so callers treat it separately.
    pub fn is_moving(&self, p: &TrackParams) -> bool {
        self.members.len() >= 2 && (self.shift >= p.min_shift || self.growth >= p.min_growth)
    }
}

/// A track while it is being built: the public part plus what matching needs.
struct Live {
    track: Track,
    first: [f32; 4],
    last: [f32; 4],
    last_frame: usize,
}

/// A possible match of one live track with one observation in the current frame.
struct Pair {
    iou: f32,
    dist: f32,
    track: usize,
    obs: usize,
}

fn height(b: &[f32; 4]) -> f32 {
    b[3] - b[1]
}

/// Centre of a box with x scaled by `aspect`, so distances are in frame-height units.
fn centre(b: &[f32; 4], aspect: f32) -> (f32, f32) {
    ((b[0] + b[2]) * 0.5 * aspect, (b[1] + b[3]) * 0.5)
}

fn distance(a: &[f32; 4], b: &[f32; 4], aspect: f32) -> f32 {
    let (ax, ay) = centre(a, aspect);
    let (bx, by) = centre(b, aspect);
    (ax - bx).hypot(ay - by)
}

/// Links the observations of consecutive frames into tracks.
///
/// `aspect` is frame width / height: x distances are multiplied by it so that all distances
/// are in frame-height units (a 0.1 step sideways is longer on 16:9 than on 1:1).
/// Matching is greedy and one-to-one, best pairs first (IoU descending, then distance
/// ascending, then track id and observation index), so the result is deterministic.
/// Tracks are returned in creation order.
pub fn associate(frames: &[&[Obs]], aspect: f32, p: &TrackParams) -> Vec<Track> {
    let mut live: Vec<Live> = Vec::new();
    for (f, obs) in frames.iter().enumerate() {
        let pairs = candidate_pairs(&live, obs, f, aspect, p);
        let mut obs_taken = vec![false; obs.len()];
        let mut track_taken = vec![false; live.len()];
        for pair in pairs {
            if obs_taken[pair.obs] || track_taken[pair.track] {
                continue;
            }
            obs_taken[pair.obs] = true;
            track_taken[pair.track] = true;
            extend(&mut live[pair.track], f, pair.obs, &obs[pair.obs], aspect);
        }
        for (i, o) in obs.iter().enumerate() {
            if !obs_taken[i] {
                let id = live.len() as u32 + 1;
                live.push(start(id, f, i, o));
            }
        }
    }
    live.into_iter().map(|l| l.track).collect()
}

/// All admissible (track, observation) pairs for frame `f`, best first.
fn candidate_pairs(
    live: &[Live],
    obs: &[Obs],
    f: usize,
    aspect: f32,
    p: &TrackParams,
) -> Vec<Pair> {
    let mut pairs = Vec::new();
    for (t, l) in live.iter().enumerate() {
        // Active: last seen no earlier than `max_gap` frames before the previous frame.
        if l.last_frame + 1 + p.max_gap < f {
            continue;
        }
        for (o, ob) in obs.iter().enumerate() {
            if ob.label != l.track.label {
                continue;
            }
            let overlap = iou(&l.last, &ob.bbox);
            let dist = distance(&l.last, &ob.bbox, aspect);
            if overlap >= p.min_iou || dist <= p.max_dist * height(&l.last) {
                pairs.push(Pair {
                    iou: overlap,
                    dist,
                    track: t,
                    obs: o,
                });
            }
        }
    }
    pairs.sort_by(|a, b| {
        b.iou
            .total_cmp(&a.iou)
            .then(a.dist.total_cmp(&b.dist))
            .then(a.track.cmp(&b.track))
            .then(a.obs.cmp(&b.obs))
    });
    pairs
}

fn start(id: u32, frame: usize, index: usize, o: &Obs) -> Live {
    Live {
        track: Track {
            id,
            label: o.label,
            members: vec![(frame, index)],
            shift: 0.0,
            growth: 0.0,
        },
        first: o.bbox,
        last: o.bbox,
        last_frame: frame,
    }
}

/// Adds a member and updates the running maxima of shift and growth.
fn extend(l: &mut Live, frame: usize, index: usize, o: &Obs, aspect: f32) {
    let h0 = height(&l.first);
    // A zero-height first box has no scale to measure against; leave the maxima alone.
    if h0 > 0.0 {
        l.track.shift = l.track.shift.max(distance(&l.first, &o.bbox, aspect) / h0);
        l.track.growth = l.track.growth.max((height(&o.bbox) / h0 - 1.0).abs());
    }
    l.track.members.push((frame, index));
    l.last = o.bbox;
    l.last_frame = frame;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(label: Label, cx: f32, cy: f32, w: f32, h: f32) -> Obs {
        Obs {
            label,
            score: 0.9,
            bbox: [cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0],
        }
    }

    fn person(cx: f32, cy: f32, w: f32, h: f32) -> Obs {
        obs(Label::Person, cx, cy, w, h)
    }

    fn run(frames: &[Vec<Obs>], aspect: f32, p: &TrackParams) -> Vec<Track> {
        let refs: Vec<&[Obs]> = frames.iter().map(|f| f.as_slice()).collect();
        associate(&refs, aspect, p)
    }

    #[test]
    fn jitter_is_one_track_and_not_moving() {
        let h = 0.2;
        let frames: Vec<Vec<Obs>> = (0..6)
            .map(|i| {
                let j = if i % 2 == 0 { 0.01 } else { -0.01 } * h;
                vec![person(0.5 + j, 0.5 - j, 0.1 + j, h + j)]
            })
            .collect();
        let tracks = run(&frames, 1.0, &TrackParams::NORMAL);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].members.len(), 6);
        assert!(!tracks[0].is_moving(&TrackParams::NORMAL));
    }

    #[test]
    fn walking_box_is_moving() {
        let h = 0.2;
        let frames: Vec<Vec<Obs>> = (0..6)
            .map(|i| vec![person(0.1 + 0.4 * h * i as f32, 0.5, 0.1, h)])
            .collect();
        let tracks = run(&frames, 1.0, &TrackParams::NORMAL);
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].shift >= 1.9, "shift {}", tracks[0].shift);
        assert!(tracks[0].is_moving(&TrackParams::NORMAL));
    }

    #[test]
    fn growing_box_is_moving_through_growth() {
        let frames: Vec<Vec<Obs>> = (0..4)
            .map(|i| {
                let s = 1.1_f32.powi(i);
                vec![person(0.5, 0.5, 0.1 * s, 0.2 * s)]
            })
            .collect();
        let tracks = run(&frames, 1.0, &TrackParams::NORMAL);
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].shift < TrackParams::NORMAL.min_shift);
        assert!(tracks[0].growth >= TrackParams::NORMAL.min_growth);
        assert!(tracks[0].is_moving(&TrackParams::NORMAL));
    }

    #[test]
    fn different_labels_do_not_share_a_track() {
        let frames = vec![
            vec![
                person(0.5, 0.5, 0.1, 0.2),
                obs(Label::Vehicle, 0.5, 0.5, 0.1, 0.2),
            ],
            vec![
                person(0.5, 0.5, 0.1, 0.2),
                obs(Label::Vehicle, 0.5, 0.5, 0.1, 0.2),
            ],
        ];
        let tracks = run(&frames, 1.0, &TrackParams::NORMAL);
        assert_eq!(tracks.len(), 2);
        assert_ne!(tracks[0].label, tracks[1].label);
        assert!(tracks.iter().all(|t| t.members.len() == 2));
    }

    #[test]
    fn gap_of_one_is_bridged_and_gap_of_two_is_not() {
        let b = person(0.5, 0.5, 0.1, 0.2);
        let gap1 = run(&[vec![b], vec![], vec![b]], 1.0, &TrackParams::NORMAL);
        assert_eq!(gap1.len(), 1);
        assert_eq!(gap1[0].members, vec![(0, 0), (2, 0)]);

        let gap2 = run(
            &[vec![b], vec![], vec![], vec![b]],
            1.0,
            &TrackParams::NORMAL,
        );
        assert_eq!(gap2.len(), 2);
    }

    #[test]
    fn crossing_people_keep_their_ids() {
        // A walks right, B walks left, on slightly different rows; boxes overlap mid-way.
        let frames: Vec<Vec<Obs>> = (0..5)
            .map(|i| {
                let x = 0.1 * i as f32;
                vec![
                    person(0.3 + x, 0.45, 0.1, 0.3),
                    person(0.7 - x, 0.55, 0.1, 0.3),
                ]
            })
            .collect();
        let tracks = run(&frames, 1.0, &TrackParams::NORMAL);
        assert_eq!(tracks.len(), 2);
        // Track 1 started as the left-hand person (index 0) and must stay index 0.
        assert!(tracks[0].members.iter().all(|&(_, i)| i == 0));
        assert!(tracks[1].members.iter().all(|&(_, i)| i == 1));
        assert_eq!(tracks[0].id, 1);
        assert_eq!(tracks[1].id, 2);
    }

    #[test]
    fn empty_inputs_are_fine() {
        assert!(run(&[], 1.0, &TrackParams::NORMAL).is_empty());
        let frames: Vec<Vec<Obs>> = vec![vec![], vec![], vec![]];
        assert!(run(&frames, 1.0, &TrackParams::NORMAL).is_empty());
    }

    #[test]
    fn single_member_is_not_moving() {
        let tracks = run(&[vec![person(0.5, 0.5, 0.1, 0.2)]], 1.0, &TrackParams::HIGH);
        assert_eq!(tracks.len(), 1);
        assert_eq!((tracks[0].shift, tracks[0].growth), (0.0, 0.0));
        assert!(!tracks[0].is_moving(&TrackParams::HIGH));
    }

    #[test]
    fn sideways_shift_counts_more_on_wide_frames() {
        // 0.05 of the width on a box 0.2 of the height tall: 0.25 heights on 1:1, ~0.44 on 16:9.
        let frames = vec![
            vec![person(0.5, 0.5, 0.1, 0.2)],
            vec![person(0.55, 0.5, 0.1, 0.2)],
        ];
        let p = TrackParams::NORMAL;
        assert!(!run(&frames, 1.0, &p)[0].is_moving(&p));
        assert!(run(&frames, 16.0 / 9.0, &p)[0].is_moving(&p));
    }
}

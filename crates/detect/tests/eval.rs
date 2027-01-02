//! Accuracy evaluation: false positives and misses of 0.6.0's checks ("before") against the
//! current defaults ("after"), on synthetic scenes built from the committed fixtures.
//!
//! Run it with
//! `NVRLINK_MODEL_DIR=target/models NVRLINK_REQUIRE_MODEL=1 cargo test --release -p detect --test eval -- --nocapture`.
//! It prints one table per model. Both columns run the real `detect::check::run`:
//! - before: `CheckConfig::v060(Normal)` on the frames at t = 0, 1 and 2 s (what 0.6.0 took);
//! - after: `CheckConfig::preset(Normal)` on every frame from t = -1.5 s to +2.0 s (pre-event
//!   frames plus live frames every 0.5 s).
//!
//! Without a model file the test prints "skipped" and passes, like `fixtures.rs`; with
//! `NVRLINK_REQUIRE_MODEL=1` a missing model fails. Only the Standard model runs, unless
//! `NVRLINK_EVAL_MODELS=all`.
//!
//! # Your own clips (never committed)
//! Set `NVRLINK_EVAL_DIR` to a folder (the repo's `/eval-local` is git-ignored) holding PNG
//! frame sequences and a `manifest.json`: an array of
//! `{"name": "gate", "frames": ["g0.png", "g1.png", ...], "t_ms": [-1500, -1000, ...],
//!   "expect": ["Person"], "hd": false}`.
//! `expect` lists the kinds (`Person`, `Vehicle`, `Animal`) present *and moving* in
//! [-1.5, +2.0] s around the push (t = 0); `hd` marks main-stream frames in the name.
//! Frames may be any size, RGB or RGBA, 8-bit. Scenes are scored like the synthetic ones.

#[path = "eval/scenes.rs"]
mod scenes;
#[path = "eval/score.rs"]
mod score;

use std::path::{Path, PathBuf};

use detect::{
    CheckConfig, CheckFrame, Detector, Label, MODELS, ModelSpec, Preset, check::run, verify,
};
use scenes::Scene;
use score::{Outcome, Row, Tally};

/// Where the models live: `NVRLINK_MODEL_DIR`, else `target/models`, relative to the workspace
/// root (as in `fixtures.rs`).
fn model_dir() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir =
        std::env::var_os("NVRLINK_MODEL_DIR").map_or_else(|| "target/models".into(), PathBuf::from);
    root.join(dir)
}

/// The detector for `spec`, or `None` (after saying so) when its file is absent.
fn load(spec: &ModelSpec) -> Option<Detector> {
    let path = model_dir().join(spec.file);
    if !path.exists() {
        assert!(
            std::env::var_os("NVRLINK_REQUIRE_MODEL").is_none(),
            "NVRLINK_REQUIRE_MODEL is set but {} is missing; run ci/fetch-models.sh target/models",
            path.display()
        );
        eprintln!("skipped: model not found; run ci/fetch-models.sh target/models");
        return None;
    }
    verify(&path, spec).expect("model file matches its pinned SHA-256");
    Some(Detector::load(&path, spec).expect("model loads"))
}

/// Index of the frame whose time is closest to `t`.
fn nearest(t_ms: &[i64], t: i64) -> usize {
    (0..t_ms.len())
        .min_by_key(|&i| (t_ms[i] - t).abs())
        .expect("a scene has frames")
}

/// The times, in ms, whose frames a check gets today.
const CHECKED: std::ops::RangeInclusive<i64> = -1500..=2000;

/// The frames 0.6.0 would have taken, each once: compared with itself, nothing in a frame
/// moves.
fn checked_before(t_ms: &[i64]) -> Vec<usize> {
    let mut picks: Vec<usize> = [0, 1000, 2000].iter().map(|&t| nearest(t_ms, t)).collect();
    picks.dedup();
    picks
}

/// Runs one check over the frames `picks` of `scene`.
fn check(d: &Detector, scene: &Scene, picks: &[usize], cfg: &CheckConfig) -> Outcome {
    let frames: Vec<CheckFrame> = picks
        .iter()
        .map(|&i| CheckFrame {
            image: scene.frames[i].image(),
            t_ms: scene.t_ms[i],
        })
        .collect();
    let report = run(d, &frames, cfg, &|| None).expect("the check runs");
    if std::env::var("NVRLINK_EVAL_DUMP").is_ok_and(|v| v == scene.name) {
        println!("--- {} ({} frames) ---", scene.name, frames.len());
        for b in &report.boxes {
            println!("{b:?}");
        }
    }
    Outcome {
        found: report.found.iter().map(|(l, _)| *l).collect(),
        ms: report.frames.iter().map(|f| f.ms).sum(),
    }
}

/// Scores `scene` with 0.6.0's settings and with the current defaults.
fn score_scene(d: &Detector, scene: &Scene) -> Row {
    let before_picks = checked_before(&scene.t_ms);
    let after_picks: Vec<usize> = (0..scene.t_ms.len())
        .filter(|&i| CHECKED.contains(&scene.t_ms[i]))
        .collect();
    Row {
        scene: scene.name.clone(),
        expect: scene.expect.clone(),
        before: check(d, scene, &before_picks, &CheckConfig::v060(Preset::Normal)),
        after: check(d, scene, &after_picks, &CheckConfig::preset(Preset::Normal)),
    }
}

fn parse_label(s: &str) -> Result<Label, String> {
    match s {
        "Person" => Ok(Label::Person),
        "Vehicle" => Ok(Label::Vehicle),
        "Animal" => Ok(Label::Animal),
        other => Err(format!(
            "unknown kind {other:?} (Person, Vehicle or Animal)"
        )),
    }
}

/// Reads the scenes of a local evaluation folder (format at the top of this file).
fn local_scenes(dir: &Path) -> Result<Vec<Scene>, String> {
    let path = dir.join("manifest.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let entries = doc.as_array().ok_or("manifest.json must be an array")?;
    entries
        .iter()
        .map(|e| {
            let name = e["name"].as_str().ok_or("a scene needs a name")?;
            let strings = |key: &str| -> Result<Vec<&str>, String> {
                e[key]
                    .as_array()
                    .ok_or(format!("{name}: {key} must be an array"))?
                    .iter()
                    .map(|v| v.as_str().ok_or(format!("{name}: {key} must hold strings")))
                    .collect()
            };
            let t_ms: Vec<i64> = e["t_ms"]
                .as_array()
                .ok_or(format!("{name}: t_ms must be an array"))?
                .iter()
                .map(|v| v.as_i64().ok_or(format!("{name}: t_ms must hold integers")))
                .collect::<Result<_, _>>()?;
            let frames = strings("frames")?
                .iter()
                .map(|f| scenes::Rgb::load(&dir.join(f)))
                .collect::<Result<Vec<_>, _>>()?;
            if frames.len() != t_ms.len() || frames.len() < 2 {
                return Err(format!(
                    "{name}: needs matching frames and t_ms, at least 2"
                ));
            }
            if t_ms.iter().filter(|t| CHECKED.contains(t)).count() < 2
                || checked_before(&t_ms).len() < 2
            {
                return Err(format!(
                    "{name}: needs frames near 0 and after 500 ms, between {} and {} ms",
                    CHECKED.start(),
                    CHECKED.end()
                ));
            }
            let expect = strings("expect")?
                .into_iter()
                .map(parse_label)
                .collect::<Result<_, _>>()
                .map_err(|e| format!("{name}: {e}"))?;
            let hd = if e["hd"].as_bool().unwrap_or(false) {
                " (hd)"
            } else {
                ""
            };
            Ok(Scene {
                name: format!("local:{name}{hd}"),
                expect,
                frames,
                t_ms,
            })
        })
        .collect()
}

fn models() -> Vec<&'static ModelSpec> {
    if std::env::var("NVRLINK_EVAL_MODELS").is_ok_and(|v| v == "all") {
        MODELS.iter().collect()
    } else {
        vec![&MODELS[0]]
    }
}

#[test]
fn before_and_after_table() {
    for spec in models() {
        let Some(d) = load(spec) else { continue };
        let mut rows = Vec::new();
        for (name, build) in scenes::synthetic() {
            eprintln!("scene {name} ...");
            rows.push(score_scene(&d, &build()));
        }
        if let Some(dir) = std::env::var_os("NVRLINK_EVAL_DIR") {
            for s in local_scenes(Path::new(&dir)).unwrap_or_else(|e| panic!("{e}")) {
                rows.push(score_scene(&d, &s));
            }
        }
        println!("\n{}", score::table(spec.label, &rows));
        let (before, after): (Tally, Tally) = score::totals(&rows);
        assert!(
            after.errors() < before.errors(),
            "{}: after ({} mistakes) is not better than before ({})",
            spec.label,
            after.errors(),
            before.errors()
        );
        // The crops' reason to exist: a distant person in a main-stream frame.
        let hd = rows
            .iter()
            .find(|r| r.scene == "far_person_hd")
            .expect("the scene is in the list");
        assert!(
            hd.after.found.contains(&Label::Person) && !hd.before.found.contains(&Label::Person),
            "{}: far_person_hd should be found by after only",
            spec.label
        );
    }
}

#[test]
fn nearest_picks_the_closest_time() {
    let t = [-1500, -1000, -500, 0, 500, 1000];
    assert_eq!(nearest(&t, 0), 3);
    assert_eq!(nearest(&t, 900), 5);
    assert_eq!(nearest(&t, -2000), 0);
}

#[test]
fn a_frame_is_picked_once() {
    assert_eq!(checked_before(&[0, 400]), [0, 1]);
    assert_eq!(checked_before(&[-1500, -1000, 0]), [2]);
    assert_eq!(checked_before(&[0, 1000, 2000]), [0, 1, 2]);
}

#[test]
fn local_folder_manifest_is_validated() {
    let dir = std::env::temp_dir().join(format!("detect-eval-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        r#"[{"name":"x","frames":["a.png"],"t_ms":[0,1000],"expect":["Cat"]}]"#,
    )
    .unwrap();
    let err = local_scenes(&dir)
        .err()
        .expect("a bad manifest is an error");
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(err.contains("a.png") || err.contains("Cat"), "{err}");
}

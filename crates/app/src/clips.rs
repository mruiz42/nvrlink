//! Saved clips: a queue of downloads (one at a time), and their notice in the toolbar.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bc::bc_protocol::StreamKind;
use eframe::egui;

use crate::fetch::{self, Progress};
use crate::pipeline::{self, LiveOpts, Repaint};

/// The newest footage a recorder can send is about a second behind; "the last N seconds"
/// waits this long first so they are all there.
const SETTLE: Duration = Duration::from_secs(2);
/// How long a finished save stays in the toolbar.
const SHOWN: Duration = Duration::from_secs(10);

/// What to save.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Span {
    /// Display-time seconds, inclusive.
    Range(i64, i64),
    /// The last `secs` seconds before `unix_at` (the click).
    Last { secs: i64, unix_at: i64 },
}

type Outcome = Arc<Mutex<Option<Result<fetch::Saved, String>>>>;

struct Job {
    camera: String,
    progress: Arc<Progress>,
    result: Outcome,
    /// When it finished (it leaves the toolbar a while later).
    done_at: Option<Instant>,
}

#[derive(Default)]
pub struct Clips {
    jobs: Vec<Job>,
    /// Saves take turns: one download at a time.
    turn: Arc<tokio::sync::Mutex<()>>,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Clips {
    /// Save `span` of the camera behind `opts` (its HD stream) to the clips folder.
    pub fn start(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        opts: LiveOpts,
        camera: String,
        span: Span,
    ) {
        let progress = Arc::new(Progress::default());
        let result: Outcome = Arc::default();
        self.jobs.push(Job {
            camera: camera.clone(),
            progress: progress.clone(),
            result: result.clone(),
            done_at: None,
        });
        let turn = self.turn.clone();
        rt.spawn(async move {
            let _turn = turn.lock().await;
            let r = if progress.cancelled() {
                Err("cancelled".to_owned())
            } else {
                save(&opts, &camera, span, &progress)
                    .await
                    .map_err(|e| format!("{e:#}"))
            };
            if let Err(e) = &r {
                log::warn!("saving a clip of {camera}: {e}");
            }
            *result.lock().unwrap() = Some(r);
            repaint();
        });
    }

    /// Whether a clip is being saved, or waits for its turn.
    pub fn busy(&self) -> bool {
        self.jobs.iter().any(|j| j.result.lock().unwrap().is_none())
    }

    /// The last N seconds, ending now.
    pub fn last(secs: i64) -> Span {
        Span::Last {
            secs,
            unix_at: unix_now(),
        }
    }

    /// Toolbar notice: the save in progress (with Cancel), how many wait, and the last
    /// one finished (with Show).
    pub fn notice(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        for j in &mut self.jobs {
            if j.done_at.is_none() && j.result.lock().unwrap().is_some() {
                j.done_at = Some(now);
            }
        }
        self.jobs
            .retain(|j| j.done_at.is_none_or(|t| now.duration_since(t) < SHOWN));
        if self.jobs.is_empty() {
            return;
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
        ui.separator();
        let mut waiting = 0;
        let mut active_shown = false;
        for j in &self.jobs {
            if j.done_at.is_some() {
                continue;
            }
            if active_shown {
                waiting += 1;
                continue;
            }
            active_shown = true;
            ui.weak(format!(
                "Saving {} {:.0} %",
                j.camera,
                j.progress.fraction() * 100.0
            ));
            if ui
                .small_button("Cancel")
                .on_hover_text("Stop saving this clip")
                .clicked()
            {
                j.progress.cancel();
            }
        }
        if waiting > 0 {
            ui.weak(format!("+{waiting} waiting"));
        }
        // The most recent finished one.
        if let Some(j) = self
            .jobs
            .iter()
            .filter(|j| j.done_at.is_some())
            .max_by_key(|j| j.done_at)
        {
            match &*j.result.lock().unwrap() {
                Some(Ok(saved)) => {
                    let where_ = saved.path.display().to_string();
                    if saved.ends_early {
                        ui.colored_label(crate::app::ERROR_TEXT, "Clip saved, ends early")
                            .on_hover_text(format!(
                                "The camera changed video format partway, so the clip \
                                 stops there. Save the rest as a clip of its own.\n{where_}"
                            ));
                    } else {
                        ui.label("Clip saved").on_hover_text(where_);
                    }
                    if ui.small_button("Show").clicked() {
                        crate::snapshot::reveal(&saved.path);
                    }
                }
                Some(Err(e)) if e == "cancelled" => {
                    ui.weak("Clip cancelled");
                }
                Some(Err(e)) => {
                    ui.colored_label(crate::app::ERROR_TEXT, "Clip failed")
                        .on_hover_text(e);
                }
                None => {}
            }
        }
    }
}

async fn save(
    opts: &LiveOpts,
    camera: &str,
    span: Span,
    progress: &Progress,
) -> anyhow::Result<fetch::Saved> {
    let cam = pipeline::connect(opts).await?;
    // The clip's times are display time (fetch converts to the device's).
    pipeline::shift(&opts.guard, &cam).await?;
    let offset = crate::clock::display_offset();
    let (from, to) = match span {
        Span::Range(a, b) => (a, b),
        Span::Last { secs, unix_at } => {
            let ready = unix_at + SETTLE.as_secs() as i64;
            let wait = (ready - unix_now()).clamp(0, SETTLE.as_secs() as i64);
            tokio::time::sleep(Duration::from_secs(wait as u64)).await;
            let t = unix_at + offset;
            (t - secs, t)
        }
    };
    let dir = fetch::clips_dir();
    std::fs::create_dir_all(&dir)?;
    let path = crate::snapshot::unique_path(&dir, &fetch::file_name(camera, from));
    fetch::save_clip(
        &cam,
        &opts.guard,
        StreamKind::Main,
        from,
        to,
        &path,
        progress,
    )
    .await
}

//! nvrlink: native NVR/camera client.

mod alerts;
mod app;
mod audio;
mod cache;
mod camera_settings;
mod camera_settings_ui;
mod changelog;
mod clips;
mod clock;
mod creds;
mod device_clock;
mod discover;
mod event_clips;
mod evidence;
mod evidence_ui;
mod fake;
mod fetch;
mod groups;
mod guard;
mod guard_ui;
mod labeler;
mod labels;
mod layout;
mod lens;
mod logfile;
mod login;
mod model;
mod notify;
mod open_files;
mod pipeline;
mod playback;
mod ptz;
mod render;
mod restart;
mod settings;
mod settings_ui;
mod siren;
mod snapshot;
mod storage;
mod stream_settings;
mod streams;
mod talk;
mod tune_ui;
mod users;
mod users_ui;
mod watch;
mod zoom;

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bc::bc_protocol::StreamKind;
use eframe::egui;
use video::{Codec, HwMode};

use app::{ArrangeOpts, Channel};
use pipeline::Source;

const HELP: &str = "\
nvrlink: native camera/NVR viewer

USAGE:
    nvrlink [--host <IP>] [--channels 0,1,…] [OPTIONS]   live view (sign in in the window)
    nvrlink --file <recording.h264> [--file …]           replay nvrlink-probe recordings

OPTIONS:
    --host <IP>              NVR or camera address
    --port <PORT>            [default: 9000]
    --user <USER>            [default: admin]
    --channels <LIST>        Channels to offer, e.g. 0,1,2 or 0-6 [default: all]
    --stream <sub|main>      Use this stream on every tile for this run
                             [default: the Stream quality setting, Auto]
    --file <PATH>            Replay a probe recording (needs <name>_index.jsonl next to it)
    --hw <auto|off>          Hardware decoding [default: auto]
    --layout <PRESET>        Start with this layout: 1, 4, 6, 8, 9, 10, 13, 16 or 25
    --page <N>               Start on this page (1-based)
    --fresh                  Ignore the saved arrangement
    --playback               Start in playback mode
    --allow-unencrypted      Accept every device that refuses AES encryption, for this run
                             (old firmware); video and commands then cross the network
                             readable. One device can be allowed from the sign-in window.
    --test-drag <FROM>TO>    Developer aid: script a mouse drag 2.5 s after start
                             (FROM/TO: slot:N, cam:N, bell:N or sidebar; FROM alone hovers)
    --open-settings <SECTION> Developer aid: start on the Settings page
                             (account, cameras, video, display, alerts, labels,
                             whats-new or about)
    --open-panel <TAB>       Developer aid: open the right panel on this tab
                             (alerts or tune)
    --test-minimize <A:B>    Developer aid: minimize the window A seconds after start and
                             bring it back B seconds later
    --screenshot <PATH>      Save a PPM screenshot after --screenshot-after seconds, then exit
    --screenshot-after <S>   [default: 5]

nvrlink asks for the password in its window (and can keep it in the system keychain).
For scripts, NVRLINK_PASSWORD together with --host signs in directly.
Drag cameras between tiles or from the sidebar; ←/→ change page.
";

struct Args {
    host: Option<IpAddr>,
    port: u16,
    user: String,
    channels: Option<Vec<u8>>,
    stream: Option<StreamKind>,
    files: Vec<PathBuf>,
    hw: HwMode,
    layout: Option<String>,
    page: Option<usize>,
    fresh: bool,
    playback: bool,
    allow_unencrypted: bool,
    open_settings: Option<settings_ui::Section>,
    open_panel: Option<app::RightTab>,
    test_drag: Option<String>,
    /// Seconds until the window is minimized, then until it is brought back.
    test_minimize: Option<(Duration, Duration)>,
    screenshot: Option<PathBuf>,
    screenshot_after: Duration,
}

fn parse_channels(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if let Some((a, b)) = part.split_once('-') {
            let (a, b): (u8, u8) = (a.parse()?, b.parse()?);
            out.extend(a..=b);
        } else {
            out.push(part.parse()?);
        }
    }
    Ok(out)
}

/// A number of seconds from the command line, at most a day.
fn seconds(s: &str) -> Option<Duration> {
    let d = Duration::try_from_secs_f32(s.parse().ok()?).ok()?;
    (d <= Duration::from_secs(86_400)).then_some(d)
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        host: None,
        port: 9000,
        user: "admin".into(),
        channels: None,
        stream: None,
        files: vec![],
        hw: HwMode::Auto,
        layout: None,
        page: None,
        fresh: false,
        playback: false,
        allow_unencrypted: false,
        open_settings: None,
        open_panel: None,
        test_drag: None,
        test_minimize: None,
        screenshot: None,
        screenshot_after: Duration::from_secs(5),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--host" => a.host = Some(val()?.parse().context("--host must be an IP address")?),
            "--port" => a.port = val()?.parse()?,
            "--user" => a.user = val()?,
            "--channels" => a.channels = Some(parse_channels(&val()?).context("bad --channels")?),
            "--stream" => {
                a.stream = Some(match val()?.as_str() {
                    "sub" => StreamKind::Sub,
                    "main" => StreamKind::Main,
                    s => bail!("--stream must be sub or main, got {s}"),
                })
            }
            "--file" => a.files.push(PathBuf::from(val()?)),
            "--hw" => {
                a.hw = match val()?.as_str() {
                    "auto" => HwMode::Auto,
                    "off" => HwMode::Off,
                    s => bail!("--hw must be auto or off, got {s}"),
                }
            }
            "--layout" => {
                let l = val()?;
                if layout::preset(&l).is_none() {
                    bail!("unknown --layout {l}; use one of 1, 4, 6, 8, 9, 10, 13, 16, 25");
                }
                a.layout = Some(l);
            }
            "--page" => a.page = Some(val()?.parse::<usize>()?.max(1) - 1),
            "--fresh" => a.fresh = true,
            "--playback" => a.playback = true,
            "--allow-unencrypted" => a.allow_unencrypted = true,
            "--open-settings" => {
                let v = val()?;
                a.open_settings = Some(
                    settings_ui::Section::parse(&v)
                        .with_context(|| format!("unknown settings section {v}"))?,
                );
            }
            "--open-panel" => {
                let v = val()?;
                a.open_panel = Some(
                    app::RightTab::parse(&v)
                        .with_context(|| format!("unknown panel {v}; use alerts or tune"))?,
                );
            }
            "--test-drag" => a.test_drag = Some(val()?),
            "--test-minimize" => {
                let v = val()?;
                let parsed = v
                    .split_once(':')
                    .and_then(|(a, b)| Some((seconds(a)?, seconds(b)?)));
                a.test_minimize =
                    Some(parsed.with_context(|| format!("--test-minimize wants A:B, got {v}"))?);
            }
            "--screenshot" => a.screenshot = Some(PathBuf::from(val()?)),
            "--screenshot-after" => {
                let v = val()?;
                a.screenshot_after = seconds(&v)
                    .with_context(|| format!("--screenshot-after wants seconds, got {v}"))?;
            }
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            s => bail!("unknown argument {s} (see --help)"),
        }
    }
    Ok(a)
}

fn file_channel(path: &std::path::Path) -> Result<(String, String, Source)> {
    let stem = path
        .file_stem()
        .context("bad file name")?
        .to_string_lossy()
        .into_owned();
    let codec = match path.extension().and_then(|e| e.to_str()) {
        Some("hevc" | "h265") => Codec::Hevc,
        _ => Codec::H264,
    };
    let index = path.with_file_name(format!("{stem}_index.jsonl"));
    let key = format!("{}{}", app::FILE_KEY_PREFIX, path.display());
    Ok((
        key,
        stem,
        Source::File {
            es: path.to_path_buf(),
            index,
            codec,
        },
    ))
}

fn main() -> Result<()> {
    // First, while this is the only thread (see the function).
    clock::init_display_offset();
    logfile::init();
    open_files::raise_limit();
    let args = parse_args()?;
    let rt = tokio::runtime::Runtime::new()?;

    // Offline screenshots of devices: the test clips become fake devices' cameras.
    let fake = fake::mode(!args.files.is_empty() && args.host.is_none());
    let mut channels: Vec<Channel> = Vec::new();
    for (i, f) in args.files.iter().enumerate() {
        let (mut key, name, source) = file_channel(f)?;
        if fake.is_some() {
            key = fake::clip_key(i, args.files.len());
        }
        channels.push(Channel {
            key,
            name,
            model: None,
            source,
            id: i as u64,
        });
    }
    // Scripted sign-in (no window prompt): --host plus NVRLINK_PASSWORD.
    let env_session = match (args.host, std::env::var("NVRLINK_PASSWORD")) {
        (Some(host), Ok(pw)) if args.files.is_empty() => Some(login::Session {
            host,
            port: args.port,
            user: args.user.clone(),
            password: Arc::new(pw),
            channels: args.channels.clone().unwrap_or_else(|| vec![0]),
            stream: args.stream.unwrap_or(StreamKind::Sub),
            guard: pipeline::LoginGuard::new(args.allow_unencrypted),
        }),
        _ => None,
    };
    // Files have their own arrangement; devices share one (see `app::ARRANGEMENT_KEY`).
    let files = !channels.is_empty();
    let storage_key = if files {
        "arrangement:files".to_owned()
    } else {
        app::ARRANGEMENT_KEY.to_owned()
    };
    let show_login = !files && env_session.is_none();
    let connect_opts = login::ConnectOpts {
        stream: args.stream.unwrap_or(StreamKind::Sub),
        allow_weak: args.allow_unencrypted,
    };
    let keys: Vec<String> = channels.iter().map(|c| c.key.clone()).collect();
    let arrange_opts = ArrangeOpts {
        // A screenshot never reuses a saved layout.
        fresh: args.fresh || args.screenshot.is_some(),
        layout: args.layout.clone(),
        page: args.page,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("nvrlink")
            .with_inner_size([1280.0, 800.0])
            .with_icon(app_icon()),
        renderer: eframe::Renderer::Wgpu,
        multisampling: 0,
        depth_buffer: 0,
        ..Default::default()
    };
    let test_drag = match &args.test_drag {
        Some(spec) => Some(
            app::TestDrag::parse(spec, Instant::now() + Duration::from_millis(2500))
                .map_err(|e| anyhow::anyhow!("--test-drag: {e}"))?,
        ),
        None => None,
    };
    let screenshot = args.screenshot.clone().map(|path| app::Screenshot {
        path,
        at: Instant::now() + args.screenshot_after,
        requested: false,
    });

    let result = eframe::run_native(
        "nvrlink",
        options,
        Box::new(move |cc| {
            let rs = cc
                .wgpu_render_state
                .clone()
                .context("the wgpu renderer is required")?;
            render::VideoRenderer::install(&rs);
            let ctx = cc.egui_ctx.clone();
            let repaint: pipeline::Repaint = Arc::new(move || ctx.request_repaint());
            // `--test-minimize`: from a thread of its own, so it works whatever the app
            // does (or doesn't do) while its window is hidden.
            if let Some((after, hold)) = args.test_minimize {
                let ctx = cc.egui_ctx.clone();
                std::thread::spawn(move || {
                    let root = egui::ViewportId::ROOT;
                    std::thread::sleep(after);
                    eprintln!("test minimize: minimizing");
                    ctx.send_viewport_cmd_to(root, egui::ViewportCommand::Minimized(true));
                    std::thread::sleep(hold);
                    eprintln!("test minimize: bringing the window back");
                    ctx.send_viewport_cmd_to(root, egui::ViewportCommand::Minimized(false));
                });
            }

            let last: Option<login::Remembered> = cc
                .storage
                .and_then(|s| eframe::get_value(s, login::STORAGE_KEY));
            // Devices signed in to before; from 0.4 and earlier, the one last connection.
            // A screenshot starts from defaults: the saved device list, settings and
            // panels belong to whoever last used the app, and the picture should not.
            let shot = args.screenshot.is_some();
            let known: Vec<login::Remembered> = if shot {
                Vec::new()
            } else {
                cc.storage
                    .and_then(|s| eframe::get_value(s, login::DEVICES_KEY))
                    .unwrap_or_else(|| {
                        last.iter()
                            .filter(|r| !r.host.is_empty())
                            .cloned()
                            .collect()
                    })
            };
            // 0.4 kept one arrangement per device: carry the last device's over once.
            let old_key = last
                .as_ref()
                .filter(|r| !r.host.is_empty())
                .map(|r| app::old_storage_key(&r.host, r.port));
            let arrangement = app::load_arrangement(
                cc.storage,
                &storage_key,
                files.then_some(keys.as_slice()),
                if files { None } else { old_key.as_deref() },
                &arrange_opts,
            );
            let login = show_login.then(|| {
                // Last connection, overridden by any command-line options.
                let mut r: login::Remembered = last.clone().unwrap_or_default();
                if let Some(h) = args.host {
                    let h = h.to_string();
                    if h != r.host {
                        r.saved_password = false; // a different device: don't auto sign in
                    }
                    r.host = h;
                    r.port = args.port;
                    if args.user != "admin" {
                        r.user = args.user.clone();
                    }
                }
                if let Some(c) = &args.channels {
                    r.channels = c.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
                }
                login::LoginForm::new(r, connect_opts)
            });
            let sidebar = if shot {
                true
            } else {
                cc.storage
                    .and_then(|s| eframe::get_value::<bool>(s, "sidebar"))
                    .unwrap_or(true)
            };
            // Closed unless --open-panel asks for it (App::new ors that in). The saved
            // choice would otherwise decide whether the alerts list covers the grid.
            let panel_open = if shot {
                false
            } else {
                cc.storage
                    .and_then(|s| eframe::get_value::<bool>(s, "panel"))
                    .unwrap_or(true)
            };
            let settings: settings::Settings = if shot {
                settings::Settings::default()
            } else {
                let saved = cc
                    .storage
                    .filter(|s| s.get_string(settings::STORAGE_KEY).is_some());
                saved
                    .and_then(|s| {
                        let read = eframe::get_value(s, settings::STORAGE_KEY);
                        if read.is_none() {
                            log::warn!("the saved settings could not be read: using defaults");
                        }
                        read
                    })
                    .unwrap_or_default()
            };

            Ok(Box::new(app::App::new(app::Init {
                channels,
                arrangement,
                storage_key,
                login,
                known,
                session: env_session.clone(),
                host_override: args.host.is_some(),
                connect_opts,
                start_playback: args.playback,
                sidebar,
                panel_open,
                settings,
                open_settings: args.open_settings,
                open_panel: args.open_panel,
                stream_override: args.stream,
                hw: args.hw,
                repaint,
                render_state: rs,
                screenshot,
                test_drag,
                fake,
                rt,
            })))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"));
    // Into the log file too: started from the Dock there is no terminal to show it.
    match &result {
        Ok(()) => log::info!("nvrlink exited normally"),
        Err(e) => log::error!("nvrlink stopped with an error: {e:#}"),
    }
    result
}

/// The window icon (`ci/make-icon.py`). 256px is enough for the Dock and the taskbar;
/// the `.app` and the `.exe` carry the full set.
fn app_icon() -> egui::IconData {
    let bytes = include_bytes!("../../../assets/icon/256.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&bytes[..]));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().expect("nvrlink icon is a png");
    let mut buf = vec![0; reader.output_buffer_size().expect("icon size")];
    let info = reader.next_frame(&mut buf).expect("nvrlink icon frame");
    assert_eq!(
        info.color_type,
        png::ColorType::Rgba,
        "nvrlink icon png is rgba"
    );
    egui::IconData {
        rgba: buf[..info.buffer_size()].to_vec(),
        width: info.width,
        height: info.height,
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_channels, seconds};
    use std::time::Duration;

    #[test]
    fn seconds_take_only_a_time_that_can_be_waited_for() {
        assert_eq!(seconds("2.5"), Some(Duration::from_millis(2_500)));
        assert_eq!(seconds("0"), Some(Duration::ZERO));
        for bad in ["-1", "NaN", "inf", "1e30", "90000", "soon", ""] {
            assert_eq!(seconds(bad), None, "{bad}");
        }
    }

    #[test]
    fn channel_lists() {
        assert_eq!(parse_channels("0").unwrap(), vec![0]);
        assert_eq!(parse_channels("0,2, 5").unwrap(), vec![0, 2, 5]);
        assert_eq!(parse_channels("0-3,6").unwrap(), vec![0, 1, 2, 3, 6]);
        assert!(parse_channels("x").is_err());
    }
}

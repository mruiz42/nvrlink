//! The settings kept in a camera: what there is to set, and reading and changing it.
//!
//! Each control names a value in the XML section the camera reports. A control shows only
//! when its value is there, so a camera never gets a switch for something it doesn't have.
//! Changes go one at a time through one queue per camera. Each is read back from the
//! camera, and the control then shows what the camera says, whatever was asked for.
//!
//! The message numbers, value names and ranges follow reolink_aio (MIT), which was used as
//! a protocol reference.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use bc::bc::model as msg;
use bc::bc::xml::{AbilityInfo, AbilityInfoSubModule, AbilityInfoToken};
use bc::bc::xml_edit;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};
use crate::talk::abilities;

/// The tabs of Settings → Cameras.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Detection,
    Lights,
    Picture,
    Recording,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Detection, Tab::Lights, Tab::Picture, Tab::Recording];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Detection => "Detection",
            Tab::Lights => "Lights",
            Tab::Picture => "Picture",
            Tab::Recording => "Recording",
        }
    }
}

/// A section of a camera's settings: read, and written, as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Motion,
    /// What sets off a detection of one type, by the camera's name for it.
    Ai(&'static str),
    Led,
    Spotlight,
    Picture,
    Schedule,
    Record,
}

impl Part {
    const ALL: [Part; 11] = [
        Part::Motion,
        Part::Ai("people"),
        Part::Ai("vehicle"),
        Part::Ai("dog_cat"),
        Part::Ai("face"),
        Part::Ai("package"),
        Part::Led,
        Part::Spotlight,
        Part::Picture,
        Part::Schedule,
        Part::Record,
    ];

    /// The heading its controls stand under.
    pub fn title(self) -> &'static str {
        match self {
            Part::Motion => "Motion",
            Part::Ai("people") => "People",
            Part::Ai("vehicle") => "Vehicles",
            Part::Ai("dog_cat") => "Animals",
            Part::Ai("face") => "Faces",
            Part::Ai(_) => "Packages",
            Part::Led => "Infrared and status light",
            Part::Spotlight => "Spotlight",
            Part::Picture => "Picture",
            Part::Schedule | Part::Record => "Recording",
        }
    }

    /// The messages that read it: the first the camera answers counts.
    fn get(self) -> &'static [u32] {
        match self {
            Part::Motion => &[msg::MSG_ID_GET_MOTION_ALARM],
            Part::Ai(_) => &[msg::MSG_ID_GET_AI_ALARM],
            Part::Led => &[msg::MSG_ID_GET_LED_STATUS],
            Part::Spotlight => &[
                msg::MSG_ID_GET_FLOODLIGHT,
                msg::MSG_ID_FLOODLIGHT_TASKS_READ,
            ],
            Part::Picture => &[msg::MSG_ID_GET_PICTURE],
            Part::Schedule => &[msg::MSG_ID_GET_RECORD_SCHEDULE],
            Part::Record => &[msg::MSG_ID_GET_RECORD],
        }
    }

    fn set(self) -> u32 {
        match self {
            Part::Motion => msg::MSG_ID_SET_MOTION_ALARM,
            Part::Ai(_) => msg::MSG_ID_SET_AI_ALARM,
            Part::Led => msg::MSG_ID_SET_LED_STATUS,
            Part::Spotlight => msg::MSG_ID_FLOODLIGHT_TASKS_WRITE,
            Part::Picture => msg::MSG_ID_SET_PICTURE,
            Part::Schedule => msg::MSG_ID_SET_RECORD_SCHEDULE,
            Part::Record => msg::MSG_ID_SET_RECORD,
        }
    }

    /// What the request to read it says, when it has to say which.
    fn ask(self, channel: u8) -> Option<String> {
        match self {
            Part::Ai(kind) => Some(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
                 <AiDetectCfg version=\"1.1\">\n<chn>{channel}</chn>\n<type>{kind}</type>\n\
                 </AiDetectCfg>\n</body>\n"
            )),
            _ => None,
        }
    }

    /// Whether the ability info says this login may look at it but not change it. Only
    /// when it says so: the names of most parts aren't known, and a change the camera
    /// refuses is shown as that.
    fn read_only(self, info: &AbilityInfo, channel: u8, recorder: bool) -> bool {
        let named = |name: &str| {
            let groups = [
                &info.system,
                &info.alarm,
                &info.image,
                &info.video,
                &info.io,
            ];
            let all = abilities(&groups, channel, recorder);
            let has = |kind| all.iter().any(|a| a.strip_suffix(kind) == Some(name));
            has("_ro") && !has("_rw")
        };
        // No name to go by: everything in its group is for looking only.
        let group = |g| {
            let all = abilities(&[g], channel, recorder);
            !all.is_empty() && all.iter().all(|a| a.ends_with("_ro"))
        };
        match self {
            Part::Motion => named("motion"),
            Part::Led => named("ledState"),
            Part::Ai(_) => group(&info.alarm),
            Part::Picture => group(&info.image),
            Part::Spotlight | Part::Schedule | Part::Record => false,
        }
    }
}

/// How a value is shown and what can be picked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// The camera's words for on and off.
    Switch { on: &'static str, off: &'static str },
    /// A number from `lo` to `hi`. `flip`: the camera counts the other way round, so that
    /// its lowest is shown as the highest.
    Slider { lo: i64, hi: i64, flip: bool },
    /// The camera's word, and what it is called here.
    Choice(&'static [(&'static str, &'static str)]),
}

/// One thing to set.
#[derive(Debug)]
pub struct Control {
    pub tab: Tab,
    pub part: Part,
    /// The value it reads (see [`xml_edit::locate`]).
    value: &'static str,
    /// Another value that always gets the same, where there is one.
    twin: Option<&'static str>,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    /// Ask this before setting it to the given value.
    pub confirm: Option<(&'static str, &'static str)>,
}

const ON_OFF: Kind = Kind::Switch { on: "1", off: "0" };
const BYTE: Kind = Kind::Slider {
    lo: 0,
    hi: 255,
    flip: false,
};
const PERCENT: Kind = Kind::Slider {
    lo: 0,
    hi: 100,
    flip: false,
};

const fn control(
    tab: Tab,
    part: Part,
    value: &'static str,
    label: &'static str,
    help: &'static str,
    kind: Kind,
) -> Control {
    Control {
        tab,
        part,
        value,
        twin: None,
        label,
        help,
        kind,
        confirm: None,
    }
}

const fn ai_sensitivity(kind: &'static str) -> Control {
    control(
        Tab::Detection,
        Part::Ai(kind),
        "AiDetectCfg/sensitivity",
        "Sensitivity",
        "Higher notices more, and is wrong more often.",
        PERCENT,
    )
}

const fn ai_delay(kind: &'static str) -> Control {
    control(
        Tab::Detection,
        Part::Ai(kind),
        "AiDetectCfg/stayTime",
        "Seconds in view",
        "How long it has to be in view before it counts.",
        Kind::Slider {
            lo: 0,
            hi: 8,
            flip: false,
        },
    )
}

/// Everything there is to set, in the order it is shown.
pub static CONTROLS: [Control; 25] = [
    control(
        Tab::Detection,
        Part::Motion,
        "sensInfoNew/sensitivityDefault",
        "Sensitivity",
        "Higher notices smaller movements.",
        Kind::Slider {
            lo: 1,
            hi: 50,
            flip: true,
        },
    ),
    ai_sensitivity("people"),
    ai_delay("people"),
    ai_sensitivity("vehicle"),
    ai_delay("vehicle"),
    ai_sensitivity("dog_cat"),
    ai_delay("dog_cat"),
    ai_sensitivity("face"),
    ai_delay("face"),
    ai_sensitivity("package"),
    ai_delay("package"),
    control(
        Tab::Lights,
        Part::Led,
        "LedState/state",
        "Infrared",
        "Automatic turns the infrared lights on when it gets dark.",
        Kind::Choice(&[("auto", "Automatic"), ("close", "Off")]),
    ),
    control(
        Tab::Lights,
        Part::Led,
        "LedState/IRLedBrightness",
        "Infrared brightness",
        "",
        PERCENT,
    ),
    control(
        Tab::Lights,
        Part::Led,
        "LedState/lightState",
        "Status light",
        "The small light on the camera itself.",
        Kind::Switch {
            on: "open",
            off: "close",
        },
    ),
    Control {
        twin: Some("FloodlightTask/enable"),
        ..control(
            Tab::Lights,
            Part::Spotlight,
            "FloodlightTask/alarmMode",
            "At night",
            "When the spotlight comes on.",
            Kind::Choice(&[
                ("0", "Off"),
                ("1", "When something moves"),
                ("2", "All night"),
                ("3", "On a schedule"),
            ]),
        )
    },
    control(
        Tab::Lights,
        Part::Spotlight,
        "FloodlightTask/brightness_cur",
        "Brightness",
        "",
        PERCENT,
    ),
    control(
        Tab::Picture,
        Part::Picture,
        "VideoInput/bright",
        "Brightness",
        "",
        BYTE,
    ),
    control(
        Tab::Picture,
        Part::Picture,
        "VideoInput/contrast",
        "Contrast",
        "",
        BYTE,
    ),
    control(
        Tab::Picture,
        Part::Picture,
        "VideoInput/saturation",
        "Saturation",
        "",
        BYTE,
    ),
    control(
        Tab::Picture,
        Part::Picture,
        "VideoInput/sharpen",
        "Sharpness",
        "",
        BYTE,
    ),
    control(
        Tab::Picture,
        Part::Picture,
        "DayNight/mode",
        "Day and night",
        "Automatic switches to black and white when it gets dark.",
        Kind::Choice(&[
            ("auto", "Automatic"),
            ("color", "Colour"),
            ("blackAndWhite", "Black and white"),
        ]),
    ),
    control(
        Tab::Picture,
        Part::Picture,
        "hdrSwitch",
        "HDR",
        "Evens out bright and dark parts of the picture.",
        Kind::Choice(&[("0", "Off"), ("1", "On"), ("2", "Automatic")]),
    ),
    Control {
        confirm: Some((
            "0",
            "The camera stops recording until this is switched on again.",
        )),
        ..control(
            Tab::Recording,
            Part::Schedule,
            "Record/enable",
            "Record",
            "When, and on what, follows the schedule set in the camera or recorder.",
            ON_OFF,
        )
    },
    control(
        Tab::Recording,
        Part::Record,
        "recordDelayTime",
        "Go on after an event",
        "How long recording goes on once nothing moves any more.",
        Kind::Choice(&[
            ("8", "8 seconds"),
            ("15", "15 seconds"),
            ("30", "30 seconds"),
            ("45", "45 seconds"),
            ("60", "1 minute"),
            ("120", "2 minutes"),
            ("300", "5 minutes"),
            ("600", "10 minutes"),
        ]),
    ),
    control(
        Tab::Recording,
        Part::Record,
        "packageTime",
        "Longest file",
        "Longer recordings are split into files of this length.",
        Kind::Choice(&[
            ("5", "5 minutes"),
            ("10", "10 minutes"),
            ("30", "30 minutes"),
            ("45", "45 minutes"),
            ("60", "1 hour"),
        ]),
    ),
];

/// A value the camera isn't asked to take unless it is one the control can show.
fn allowed(kind: Kind, value: &str) -> bool {
    match kind {
        Kind::Switch { on, off } => value == on || value == off,
        Kind::Slider { lo, hi, .. } => value.parse::<i64>().is_ok_and(|v| (lo..=hi).contains(&v)),
        Kind::Choice(all) => all.iter().any(|(v, _)| *v == value),
    }
}

/// How the last change of a control went.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// Being sent: this was asked for.
    Saving(String),
    Saved(Instant),
    Failed(String),
}

#[derive(Default)]
struct State {
    /// What the camera last reported of each part; an error: why it can't be read.
    parts: HashMap<Part, Result<String, String>>,
    outcomes: HashMap<usize, Outcome>,
    /// Parts this login may not change.
    read_only: HashSet<Part>,
    /// Parts not answered yet.
    reading: usize,
    /// Why the camera can't be reached at all.
    error: Option<String>,
}

impl State {
    fn value(&self, c: &Control) -> Option<String> {
        let xml = self.parts.get(&c.part)?.as_ref().ok()?;
        xml_edit::get(xml, &xml_edit::locate(xml, c.value)?)
    }
}

enum Cmd {
    Read,
    /// A control (its place in [`CONTROLS`]) and the camera's word for its new value.
    Set(usize, String),
}

/// Where the settings are.
pub enum Source {
    Camera(LiveOpts),
    /// An imaginary camera (screenshots and tests), which takes what it is given, and what
    /// it says this login may do.
    Sample(HashMap<Part, String>, Box<AbilityInfo>),
}

impl Source {
    async fn read(&self, part: Part) -> anyhow::Result<String> {
        match self {
            Source::Camera(o) => read(o, part).await.map(|(_, xml)| xml),
            Source::Sample(parts, _) => parts
                .get(&part)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("the camera doesn't have it")),
        }
    }

    /// The parts this login may not change: none when the camera doesn't say.
    async fn read_only(&self, recorder: bool) -> HashSet<Part> {
        let of = |info: &AbilityInfo, channel| {
            Part::ALL
                .into_iter()
                .filter(|p| p.read_only(info, channel, recorder))
                .collect()
        };
        match self {
            Source::Camera(o) => {
                let info = match pipeline::connect(o).await {
                    Ok(cam) => cam.get_abilityinfo().await.map_err(anyhow::Error::from),
                    Err(e) => Err(e),
                };
                match info {
                    Ok(info) => of(&info, o.channel),
                    Err(e) => {
                        log::debug!("camera settings, abilities: {e:#}");
                        HashSet::new()
                    }
                }
            }
            Source::Sample(_, info) => of(info, 0),
        }
    }

    /// Change a control and return its part as the camera reports it afterwards.
    async fn change(&mut self, c: &Control, value: &str) -> anyhow::Result<String> {
        match self {
            Source::Camera(o) => {
                let (get, now) = read(o, c.part).await?;
                let edits = edits(&now, c, value)?;
                let edits: Vec<(&str, String)> =
                    edits.iter().map(|(p, v)| (p.as_str(), v.clone())).collect();
                let cam = pipeline::connect(o).await?;
                let ask = c.part.ask(o.channel);
                Ok(cam
                    .change_setting_for(get, ask.as_deref(), c.part.set(), &edits)
                    .await?)
            }
            Source::Sample(parts, _) => {
                let now = parts.get_mut(&c.part).expect("it was shown");
                for (path, v) in edits(now, c, value)? {
                    *now = xml_edit::set(now, &path, &v)?;
                }
                Ok(now.clone())
            }
        }
    }
}

/// A part of a camera's settings, and the message that read it.
async fn read(o: &LiveOpts, part: Part) -> anyhow::Result<(u32, String)> {
    let cam = pipeline::connect(o).await?;
    let ask = part.ask(o.channel);
    let mut last = None;
    for &id in part.get() {
        match cam.read_setting_for(id, ask.as_deref()).await {
            Ok(xml) => return Ok((id, xml)),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("every part has a message").into())
}

/// The values to replace in `xml` to set `c` to `value`.
fn edits(xml: &str, c: &Control, value: &str) -> anyhow::Result<Vec<(String, String)>> {
    anyhow::ensure!(allowed(c.kind, value), "{value} can't be set here");
    let path = xml_edit::locate(xml, c.value)
        .ok_or_else(|| anyhow::anyhow!("the camera no longer reports this setting"))?;
    let mut edits = vec![(path, value.to_owned())];
    edits.extend(
        c.twin
            .and_then(|t| xml_edit::locate(xml, t))
            .map(|p| (p, value.to_owned())),
    );
    Ok(edits)
}

/// One camera's settings, while Settings → Cameras shows it.
pub struct CameraSettings {
    pub key: ChannelKey,
    /// The camera is one of a recorder's.
    pub recorder: bool,
    tx: UnboundedSender<Cmd>,
    state: Arc<Mutex<State>>,
    /// A slider being moved: nothing is sent until it is let go.
    pub moving: Option<(usize, i64)>,
    /// A change waiting for the user's yes.
    pub asking: Option<(usize, String)>,
}

impl CameraSettings {
    /// Read the settings of `key` and keep a queue open for its changes.
    pub fn open(
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        key: ChannelKey,
        recorder: bool,
        source: Source,
    ) -> Self {
        let (tx, rx) = unbounded_channel();
        let state = Arc::new(Mutex::new(State {
            reading: Part::ALL.len(),
            ..State::default()
        }));
        rt.spawn(run(source, recorder, rx, state.clone(), repaint));
        let s = Self {
            key,
            recorder,
            tx,
            state,
            moving: None,
            asking: None,
        };
        let _ = s.tx.send(Cmd::Read);
        s
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Read everything again.
    pub fn reload(&mut self) {
        {
            let mut s = self.state();
            if s.reading > 0 {
                return;
            }
            s.reading = Part::ALL.len();
            s.outcomes.clear();
        }
        let _ = self.tx.send(Cmd::Read);
    }

    pub fn reading(&self) -> bool {
        self.state().reading > 0
    }

    pub fn error(&self) -> Option<String> {
        self.state().error.clone()
    }

    /// The value of control `n`: what was just asked for, else what the camera says. None
    /// when the camera doesn't have it.
    pub fn value(&self, n: usize) -> Option<String> {
        let s = self.state();
        let now = s.value(&CONTROLS[n])?;
        Some(match s.outcomes.get(&n) {
            Some(Outcome::Saving(v)) => v.clone(),
            _ => now,
        })
    }

    pub fn outcome(&self, n: usize) -> Option<Outcome> {
        self.state().outcomes.get(&n).cloned()
    }

    /// Whether this login may only look at control `n`.
    pub fn read_only(&self, n: usize) -> bool {
        self.state().read_only.contains(&CONTROLS[n].part)
    }

    /// Set control `n`, after asking if that is called for.
    pub fn set(&mut self, n: usize, value: String) {
        if !self.read_only(n) && CONTROLS[n].confirm.is_some_and(|(v, _)| v == value) {
            self.asking = Some((n, value));
            return;
        }
        self.send(n, value);
    }

    /// The user answered the question `set` led to.
    pub fn answer(&mut self, yes: bool) {
        if let Some((n, value)) = self.asking.take()
            && yes
        {
            self.send(n, value);
        }
    }

    fn send(&mut self, n: usize, value: String) {
        if self.read_only(n) || self.value(n).as_ref() == Some(&value) {
            return;
        }
        self.state()
            .outcomes
            .insert(n, Outcome::Saving(value.clone()));
        let _ = self.tx.send(Cmd::Set(n, value));
    }
}

async fn run(
    mut source: Source,
    recorder: bool,
    mut rx: UnboundedReceiver<Cmd>,
    state: Arc<Mutex<State>>,
    repaint: Repaint,
) {
    // Ends when the page is closed or shows another camera, after what was asked for.
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Read => read_all(&source, recorder, &state, &repaint).await,
            Cmd::Set(n, value) => {
                let c = &CONTROLS[n];
                let result = source.change(c, &value).await;
                if let Err(e) = &result {
                    log::warn!("camera setting {} ({:?}): {e:#}", c.label, c.part);
                }
                // After a failure too, the control shows what the camera has now.
                let now = match &result {
                    Ok(xml) => Some(xml.clone()),
                    Err(_) => source.read(c.part).await.ok(),
                };
                let mut s = state.lock().unwrap();
                if let Some(xml) = now {
                    s.parts.insert(c.part, Ok(xml));
                }
                // A later change of the same control may be waiting: that one is shown.
                let newer = matches!(s.outcomes.get(&n), Some(Outcome::Saving(v)) if *v != value);
                if !newer {
                    s.outcomes.insert(
                        n,
                        match result {
                            Ok(_) => Outcome::Saved(Instant::now()),
                            Err(e) => Outcome::Failed(format!("{e:#}")),
                        },
                    );
                }
            }
        }
        repaint();
    }
}

async fn read_all(source: &Source, recorder: bool, state: &Mutex<State>, repaint: &Repaint) {
    if let Source::Camera(o) = source
        && let Err(e) = pipeline::connect(o).await
    {
        let mut s = state.lock().unwrap();
        s.error = Some(format!("{e:#}"));
        s.reading = 0;
        return;
    }
    let read_only = source.read_only(recorder).await;
    {
        let mut s = state.lock().unwrap();
        s.error = None;
        s.read_only = read_only;
    }
    // One at a time: a recorder passes each on to the camera, next to the video it sends.
    for part in Part::ALL {
        let got = source.read(part).await;
        if let Err(e) = &got {
            log::debug!("camera settings {part:?}: {e:#}");
        }
        let mut s = state.lock().unwrap();
        s.parts.insert(part, got.map_err(|e| format!("{e:#}")));
        s.reading -= 1;
        drop(s);
        repaint();
    }
}

/// The settings of an imaginary camera, for screenshots and tests. It has no spotlight, and
/// detects people and vehicles.
pub fn sample() -> HashMap<Part, String> {
    let body = |inner: &str| {
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n{inner}\n</body>\n")
    };
    let ai = |kind: &str, sensitivity: u8| {
        body(&format!(
            "<AiDetectCfg version=\"1.1\">\n<chn>0</chn>\n<type>{kind}</type>\n\
             <sensitivity>{sensitivity}</sensitivity>\n<stayTime>0</stayTime>\n</AiDetectCfg>"
        ))
    };
    HashMap::from([
        (
            Part::Motion,
            body(
                "<MdAlarm version=\"1.1\">\n<channelId>0</channelId>\n<sensInfoNew>\n\
                 <sensitivityDefault>11</sensitivityDefault>\n</sensInfoNew>\n</MdAlarm>",
            ),
        ),
        (Part::Ai("people"), ai("people", 60)),
        (Part::Ai("vehicle"), ai("vehicle", 55)),
        (
            Part::Led,
            body(
                "<LedState version=\"1.1\">\n<channelId>0</channelId>\n<state>auto</state>\n\
                 <lightState>open</lightState>\n<IRLedBrightness>100</IRLedBrightness>\n\
                 </LedState>",
            ),
        ),
        (
            Part::Picture,
            body(
                "<VideoInput version=\"1.1\">\n<channelId>0</channelId>\n<bright>128</bright>\n\
                 <contrast>128</contrast>\n<saturation>140</saturation>\n<hue>128</hue>\n\
                 <sharpen>128</sharpen>\n</VideoInput>\n<InputAdvanceCfg version=\"1.1\">\n\
                 <DayNight>\n<mode>auto</mode>\n</DayNight>\n</InputAdvanceCfg>",
            ),
        ),
        (
            Part::Schedule,
            body(
                "<Record version=\"1.1\">\n<channelId>0</channelId>\n<enable>1</enable>\n\
                 </Record>",
            ),
        ),
        (
            Part::Record,
            body(
                "<RecordCfg version=\"1.1\">\n<channelId>0</channelId>\n\
                 <recordDelayTime>30</recordDelayTime>\n<packageTime>45</packageTime>\n\
                 </RecordCfg>",
            ),
        ),
    ])
}

/// The camera behind a test clip. `NVRLINK_FAKE_VIEWER=1`: signed in as [`viewer`].
pub fn imaginary() -> Source {
    let may_only_look = std::env::var("NVRLINK_FAKE_VIEWER").is_ok_and(|v| v == "1");
    let info = if may_only_look {
        viewer()
    } else {
        AbilityInfo::default()
    };
    Source::Sample(sample(), Box::new(info))
}

/// A login that may look at the imaginary camera's settings and not change them.
pub fn viewer() -> AbilityInfo {
    let only = |v: &str| {
        Some(AbilityInfoToken {
            sub_module: vec![AbilityInfoSubModule {
                channel_id: Some(0),
                ability_value: v.to_owned(),
            }],
        })
    };
    AbilityInfo {
        alarm: only("motion_ro"),
        image: only("ledState_ro"),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nth(part: Part, label: &str) -> usize {
        CONTROLS
            .iter()
            .position(|c| c.part == part && c.label == label)
            .unwrap()
    }

    async fn settled(s: &CameraSettings) {
        for _ in 0..400 {
            let busy = s.reading() || {
                let st = s.state();
                st.outcomes
                    .values()
                    .any(|o| matches!(o, Outcome::Saving(_)))
            };
            if !busy {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("still busy");
    }

    async fn opened(parts: HashMap<Part, String>) -> CameraSettings {
        opened_as(parts, AbilityInfo::default()).await
    }

    async fn opened_as(parts: HashMap<Part, String>, info: AbilityInfo) -> CameraSettings {
        let rt = tokio::runtime::Handle::current();
        let source = Source::Sample(parts, Box::new(info));
        let s = CameraSettings::open(&rt, Arc::new(|| {}), "cam".into(), false, source);
        settled(&s).await;
        s
    }

    #[tokio::test]
    async fn only_what_the_camera_reports_can_be_set() {
        let s = opened(sample()).await;
        let has = |part, label| s.value(nth(part, label)).is_some();
        assert!(has(Part::Ai("people"), "Sensitivity"));
        assert!(!has(Part::Ai("dog_cat"), "Sensitivity"));
        assert!(!has(Part::Spotlight, "Brightness"), "no such part");
        assert!(!has(Part::Picture, "HDR"), "not in its part");
    }

    #[tokio::test]
    async fn a_change_is_made_in_the_cameras_own_words() {
        let mut s = opened(sample()).await;
        let light = nth(Part::Led, "Status light");
        s.set(light, "close".into());
        // Shown at once, while it is being saved.
        assert_eq!(s.value(light).as_deref(), Some("close"));
        settled(&s).await;
        assert!(matches!(s.outcome(light), Some(Outcome::Saved(_))));
        assert_eq!(s.value(light).as_deref(), Some("close"));
        // The rest of that part is as it was.
        let xml = s.state().parts[&Part::Led].clone().unwrap();
        let before = &sample()[&Part::Led];
        assert_eq!(xml, before.replace("open", "close"));
    }

    #[tokio::test]
    async fn a_refused_change_goes_back_to_what_the_camera_has() {
        let mut s = opened(sample()).await;
        let people = nth(Part::Ai("people"), "Sensitivity");
        // (Out of range: the sliders can't ask for it.)
        s.send(people, "900".into());
        settled(&s).await;
        assert!(matches!(s.outcome(people), Some(Outcome::Failed(_))));
        assert_eq!(s.value(people).as_deref(), Some("60"));
    }

    #[tokio::test]
    async fn switching_recording_off_asks_first() {
        let mut s = opened(sample()).await;
        let record = nth(Part::Schedule, "Record");
        s.set(record, "0".into());
        assert!(s.asking.is_some());
        s.answer(false);
        settled(&s).await;
        assert_eq!(s.value(record).as_deref(), Some("1"));
        s.set(record, "0".into());
        s.answer(true);
        settled(&s).await;
        assert_eq!(s.value(record).as_deref(), Some("0"));
        // Back on: no question.
        s.set(record, "1".into());
        assert!(s.asking.is_none());
    }

    fn listed(entries: &[(Option<u8>, &str)]) -> Option<AbilityInfoToken> {
        Some(AbilityInfoToken {
            sub_module: entries
                .iter()
                .map(|(c, v)| AbilityInfoSubModule {
                    channel_id: *c,
                    ability_value: (*v).to_owned(),
                })
                .collect(),
        })
    }

    #[tokio::test]
    async fn a_login_that_may_only_look_changes_nothing() {
        let mut s = opened_as(sample(), viewer()).await;
        let light = nth(Part::Led, "Status light");
        assert!(s.read_only(light));
        assert!(s.read_only(nth(Part::Ai("people"), "Sensitivity")));
        // Still shown.
        assert_eq!(s.value(light).as_deref(), Some("open"));
        s.set(light, "close".into());
        settled(&s).await;
        assert_eq!(s.value(light).as_deref(), Some("open"));
        assert!(s.outcome(light).is_none());
        // Nothing is said about recording: the camera decides.
        assert!(!s.read_only(nth(Part::Schedule, "Record")));
    }

    #[test]
    fn read_only_is_for_this_camera_and_only_when_it_says_so() {
        let info = AbilityInfo {
            alarm: listed(&[
                (Some(0), "motion_ro, sound_ro"),
                (Some(1), "motion_rw, sound_ro"),
            ]),
            image: listed(&[(None, "ledState_ro, isp_ro")]),
            ..Default::default()
        };
        let ro = |part: Part, channel, recorder| part.read_only(&info, channel, recorder);
        assert!(ro(Part::Motion, 0, true));
        assert!(!ro(Part::Motion, 1, true));
        assert!(!ro(Part::Motion, 2, true), "not listed");
        assert!(ro(Part::Ai("people"), 0, true));
        assert!(
            !ro(Part::Ai("people"), 1, true),
            "one of them can be changed"
        );
        // An entry without a channel counts for a single camera only.
        assert!(ro(Part::Led, 0, false) && ro(Part::Picture, 0, false));
        assert!(!ro(Part::Led, 0, true) && !ro(Part::Picture, 0, true));
        for part in Part::ALL {
            assert!(!part.read_only(&AbilityInfo::default(), 0, false));
        }
    }

    #[test]
    fn the_spotlight_mode_sets_both_of_its_values() {
        let xml = "<body><FloodlightTask><alarmMode>1</alarmMode><enable>1</enable>\
                   <brightness_cur>80</brightness_cur></FloodlightTask></body>";
        let c = &CONTROLS[nth(Part::Spotlight, "At night")];
        let paths: Vec<String> = edits(xml, c, "2")
            .unwrap()
            .into_iter()
            .map(|(p, v)| format!("{p}={v}"))
            .collect();
        assert_eq!(
            paths,
            ["FloodlightTask/alarmMode=2", "FloodlightTask/enable=2"]
        );
        // A camera without the second one.
        let xml = xml.replace("<enable>1</enable>", "");
        assert_eq!(edits(&xml, c, "2").unwrap().len(), 1);
    }

    #[test]
    fn the_sample_values_can_all_be_shown() {
        let parts = sample();
        for c in &CONTROLS {
            if let Some(xml) = parts.get(&c.part)
                && let Some(path) = xml_edit::locate(xml, c.value)
            {
                let v = xml_edit::get(xml, &path).unwrap();
                assert!(allowed(c.kind, &v), "{} = {v}", c.label);
            }
        }
    }
}

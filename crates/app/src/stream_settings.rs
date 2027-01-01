//! Settings → Cameras → Stream: what a camera's main and sub stream can be set to, and what
//! has to change along with it.
//!
//! A camera lists its choices as pairs: a main and a sub stream that go together, each with
//! a resolution and the frame rates and bitrates it can have at that resolution. Nothing
//! outside that list is offered or sent.
//!
//! The message numbers and value names follow reolink_aio (MIT) and neolink's protocol
//! notes, which were used as a protocol reference.

use bc::bc::xml::{EncodeTable, StreamInfoList, Support};
use bc::bc::xml_edit;

/// What can be set for one stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    /// Width and height, as `1920*1080`.
    Resolution,
    FrameRate,
    Bitrate,
    Codec,
}

pub const MAIN: &str = "mainStream";
pub const SUB: &str = "subStream";

/// One stream's resolution, and what goes with it.
#[derive(Clone, Debug, PartialEq)]
struct Mode {
    size: (u32, u32),
    frame_rates: Vec<u32>,
    bitrates: Vec<u32>,
}

/// A main and a sub stream that go together.
#[derive(Clone, Debug, PartialEq)]
struct Pair {
    main: Option<Mode>,
    sub: Option<Mode>,
}

impl Pair {
    fn mode(&self, stream: &str) -> Option<&Mode> {
        if stream == MAIN {
            self.main.as_ref()
        } else {
            self.sub.as_ref()
        }
    }

    fn has(&self, stream: &str, size: Option<(u32, u32)>) -> bool {
        self.mode(stream).map(|m| m.size) == size
    }
}

/// What a camera's streams can be set to. Empty when it doesn't say.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choices {
    pairs: Vec<Pair>,
    codec: bool,
}

impl Choices {
    /// For `channel`, from the device's stream list and its support list.
    pub fn new(list: &StreamInfoList, support: Option<&Support>, channel: u8) -> Self {
        let pairs = list
            .stream_infos
            .iter()
            .filter(|i| i.channel_bits.checked_shr(channel.into()).unwrap_or(0) & 1 == 1)
            .map(|i| {
                let mode = |name| i.encode_tables.iter().find(|t| t.name == name).map(mode);
                Pair {
                    main: mode(MAIN),
                    sub: mode(SUB),
                }
            })
            .collect();
        let codec = support.is_some_and(|s| {
            s.items
                .iter()
                .filter(|i| i.chn_id == u32::from(channel))
                .any(|i| i.encoder_select.is_some_and(|v| v > 0))
        });
        Self { pairs, codec }
    }

    /// What `value` of `stream` can be changed to, highest first, for a camera that now has
    /// the settings `xml`.
    pub fn of(&self, xml: &str, stream: &str, value: Value) -> Vec<String> {
        let sorted = |mut all: Vec<u32>| {
            all.sort_unstable_by(|a, b| b.cmp(a));
            all.dedup();
            all.iter().map(u32::to_string).collect()
        };
        match value {
            Value::Codec if self.codec => vec!["0".to_owned(), "1".to_owned()],
            Value::Codec => Vec::new(),
            Value::Resolution if !names_known(xml, stream) => Vec::new(),
            Value::Resolution => {
                let mut all: Vec<_> = self
                    .pairs_for(xml, stream)
                    .filter_map(|p| p.mode(stream))
                    .map(|m| m.size)
                    .collect();
                all.sort_unstable_by_key(|&(w, h)| {
                    std::cmp::Reverse((u64::from(w) * u64::from(h), w))
                });
                all.dedup();
                all.into_iter().map(text).collect()
            }
            Value::FrameRate => sorted(
                self.now(xml, stream)
                    .map_or(Vec::new(), |m| m.frame_rates.clone()),
            ),
            Value::Bitrate => sorted(
                self.now(xml, stream)
                    .map_or(Vec::new(), |m| m.bitrates.clone()),
            ),
        }
    }

    /// The pairs a resolution for `stream` is picked from. The sub stream follows the main
    /// one: only what goes with the main stream's resolution.
    fn pairs_for<'a>(&'a self, xml: &str, stream: &'a str) -> impl Iterator<Item = &'a Pair> {
        let main = size(xml, MAIN);
        let follows = stream == SUB && self.pairs.iter().any(|p| p.has(MAIN, main));
        self.pairs
            .iter()
            .filter(move |p| !follows || p.has(MAIN, main))
    }

    /// The mode `stream` is in, from the pair both streams are in if there is one.
    fn now(&self, xml: &str, stream: &str) -> Option<&Mode> {
        let (main, sub) = (size(xml, MAIN), size(xml, SUB));
        let own = if stream == MAIN { main } else { sub };
        own?;
        self.pairs
            .iter()
            .find(|p| p.has(MAIN, main) && p.has(SUB, sub))
            .or_else(|| self.pairs.iter().find(|p| p.has(stream, own)))?
            .mode(stream)
    }

    /// The values to replace in `xml` to set `value` of `stream` to `to`.
    ///
    /// A new resolution is written with its name, and with a frame rate and bitrate it can
    /// have. If no pair has the main stream's new resolution with the sub stream's present
    /// one, the sub stream changes to the one that goes with it.
    pub fn edits(
        &self,
        xml: &str,
        stream: &str,
        value: Value,
        to: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        anyhow::ensure!(
            self.of(xml, stream, value).iter().any(|v| v == to),
            "the camera doesn't list {to} for this"
        );
        if value != Value::Resolution {
            return Ok(vec![(path(xml, stream, element(value))?, to.to_owned())]);
        }
        let wanted = |p: &&Pair| p.mode(stream).is_some_and(|m| text(m.size) == to);
        let other = if stream == MAIN { SUB } else { MAIN };
        let kept = size(xml, other);
        let pair = self
            .pairs_for(xml, stream)
            .find(|p| wanted(p) && p.has(other, kept))
            .or_else(|| self.pairs_for(xml, stream).find(wanted))
            .ok_or_else(|| anyhow::anyhow!("the camera doesn't list {to} for this"))?;
        let mut edits = Vec::new();
        if let Some(mode) = pair.mode(stream) {
            resize(xml, stream, mode, &mut edits)?;
        }
        if stream == MAIN
            && kept.is_some()
            && let Some(sub) = pair.sub.as_ref().filter(|m| Some(m.size) != kept)
        {
            anyhow::ensure!(
                names_known(xml, SUB),
                "the sub stream would have to change too, in a way nvrlink doesn't know"
            );
            resize(xml, SUB, sub, &mut edits)?;
        }
        Ok(edits)
    }
}

fn mode(t: &EncodeTable) -> Mode {
    let numbers = |table: &str| {
        table
            .split(',')
            .filter_map(|v| v.trim().parse().ok())
            .collect()
    };
    Mode {
        size: (t.resolution.width, t.resolution.height),
        frame_rates: numbers(&t.framerate_table),
        bitrates: numbers(&t.bitrate_table),
    }
}

fn text((w, h): (u32, u32)) -> String {
    format!("{w}*{h}")
}

fn element(value: Value) -> &'static str {
    match value {
        Value::Resolution => "width",
        Value::FrameRate => "frame",
        Value::Bitrate => "bitRate",
        Value::Codec => "videoEncType",
    }
}

fn path(xml: &str, stream: &str, element: &str) -> anyhow::Result<String> {
    xml_edit::locate(xml, &format!("{stream}/{element}"))
        .ok_or_else(|| anyhow::anyhow!("the camera no longer reports this setting"))
}

fn read(xml: &str, stream: &str, element: &str) -> Option<String> {
    xml_edit::get(xml, &xml_edit::locate(xml, &format!("{stream}/{element}"))?)
}

fn size(xml: &str, stream: &str) -> Option<(u32, u32)> {
    let side = |e| read(xml, stream, e)?.parse().ok().filter(|v| *v > 0);
    Some((side("width")?, side("height")?))
}

/// The camera names its resolutions the one way we know, `1920*1080`, or not at all.
fn names_known(xml: &str, stream: &str) -> bool {
    read(xml, stream, "resolutionName").is_none_or(|n| size(xml, stream).map(text) == Some(n))
}

/// What the settings `xml` say `value` of `stream` is now. None when they don't, or for a
/// stream that is off.
pub fn get(xml: &str, stream: &str, value: Value) -> Option<String> {
    let size = size(xml, stream)?;
    match value {
        Value::Resolution => Some(text(size)),
        v => read(xml, stream, element(v)).filter(|v| !v.is_empty()),
    }
}

/// How a value is shown.
pub fn label(value: Value, v: &str) -> String {
    match (value, v) {
        (Value::Resolution, _) => v.replace('*', " × "),
        (Value::FrameRate, _) => format!("{v} per second"),
        (Value::Bitrate, _) => format!("{v} kbit/s"),
        (Value::Codec, "0") => "H.264".to_owned(),
        (Value::Codec, "1") => "H.265".to_owned(),
        (Value::Codec, _) => v.to_owned(),
    }
}

/// Put `stream` in `mode`.
fn resize(
    xml: &str,
    stream: &str,
    mode: &Mode,
    edits: &mut Vec<(String, String)>,
) -> anyhow::Result<()> {
    if let Ok(name) = path(xml, stream, "resolutionName") {
        edits.push((name, text(mode.size)));
    }
    edits.push((path(xml, stream, "width")?, mode.size.0.to_string()));
    edits.push((path(xml, stream, "height")?, mode.size.1.to_string()));
    for (value, listed) in [
        (Value::FrameRate, &mode.frame_rates),
        (Value::Bitrate, &mode.bitrates),
    ] {
        let now = read(xml, stream, element(value)).and_then(|v| v.parse().ok());
        if let Some(v) = now.and_then(|now| nearest(now, listed)) {
            edits.push((path(xml, stream, element(value))?, v.to_string()));
        }
    }
    Ok(())
}

/// The value to use instead of `now` when `listed` doesn't have it: the next lower one, or
/// the lowest. None when `now` can stay (0 isn't a rate: the camera's own affair).
fn nearest(now: u32, listed: &[u32]) -> Option<u32> {
    if now == 0 || listed.contains(&now) {
        return None;
    }
    let lower = listed.iter().filter(|v| **v < now).max();
    lower.or(listed.iter().min()).copied()
}

/// The stream settings of an imaginary camera (screenshots and tests).
pub const SAMPLE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
    <Compression version=\"1.1\">\n<channelId>0</channelId>\n\
    <isNoTranslateFrame>1</isNoTranslateFrame>\n<mainStream>\n<audio>1</audio>\n\
    <resolutionName>2560*1440</resolutionName>\n<width>2560</width>\n<height>1440</height>\n\
    <encoderType>vbr</encoderType>\n<frame>25</frame>\n<bitRate>3072</bitRate>\n\
    <encoderProfile>high</encoderProfile>\n<videoEncType>0</videoEncType>\n</mainStream>\n\
    <subStream>\n<audio>1</audio>\n<resolutionName>640*360</resolutionName>\n\
    <width>640</width>\n<height>360</height>\n<encoderType>vbr</encoderType>\n\
    <frame>10</frame>\n<bitRate>256</bitRate>\n<encoderProfile>high</encoderProfile>\n\
    <videoEncType>0</videoEncType>\n</subStream>\n</Compression>\n</body>\n";

/// What that camera can be set to.
pub fn sample_choices() -> Choices {
    let mode = |size, frame_rates: &[u32], bitrates: &[u32]| {
        Some(Mode {
            size,
            frame_rates: frame_rates.to_vec(),
            bitrates: bitrates.to_vec(),
        })
    };
    let sub = |size| mode(size, &[15, 10, 7, 4], &[64, 128, 160, 192, 256, 384, 512]);
    let fast = [25, 22, 20, 18, 16, 15, 12, 10, 8, 6, 4, 2];
    let small = [1024, 1536, 2048, 3072, 4096, 5120, 6144, 7168, 8192];
    Choices {
        pairs: vec![
            Pair {
                main: mode(
                    (3840, 2160),
                    &[20, 18, 16, 15, 12, 10, 8, 6, 4, 2],
                    &[4096, 5120, 6144, 7168, 8192],
                ),
                sub: sub((640, 360)),
            },
            Pair {
                main: mode((2560, 1440), &fast, &small),
                sub: sub((640, 360)),
            },
            Pair {
                main: mode((2560, 1920), &fast, &small),
                sub: sub((640, 480)),
            },
        ],
        codec: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::xml::{StreamInfo, StreamResolution, SupportItem};

    /// `xml` with the changes that set a value.
    fn set(c: &Choices, xml: &str, stream: &str, value: Value, to: &str) -> String {
        let edits = c.edits(xml, stream, value, to).unwrap();
        edits
            .iter()
            .fold(xml.to_owned(), |x, (p, v)| xml_edit::set(&x, p, v).unwrap())
    }

    #[test]
    fn only_what_goes_with_the_resolution_is_offered() {
        let c = sample_choices();
        let of = |stream, value| c.of(SAMPLE, stream, value);
        assert_eq!(
            of(MAIN, Value::Resolution),
            ["3840*2160", "2560*1920", "2560*1440"]
        );
        // 640*480 goes with 2560*1920 only.
        assert_eq!(of(SUB, Value::Resolution), ["640*360"]);
        assert_eq!(of(MAIN, Value::FrameRate)[0], "25");
        assert_eq!(of(SUB, Value::FrameRate), ["15", "10", "7", "4"]);
        assert_eq!(of(MAIN, Value::Codec), ["0", "1"]);
        let uhd = set(&c, SAMPLE, MAIN, Value::Resolution, "3840*2160");
        assert_eq!(c.of(&uhd, MAIN, Value::FrameRate)[0], "20");
        for (value, to) in [
            (Value::Bitrate, "9999"),
            (Value::Resolution, "1*1"),
            (Value::Codec, "2"),
        ] {
            assert!(c.edits(SAMPLE, MAIN, value, to).is_err(), "{to}");
        }
        assert!(c.edits(&uhd, MAIN, Value::Bitrate, "1024").is_err());
    }

    #[test]
    fn one_value_changes_and_nothing_else() {
        let c = sample_choices();
        assert_eq!(
            set(&c, SAMPLE, SUB, Value::Bitrate, "512"),
            SAMPLE.replace(">256<", ">512<")
        );
        assert_eq!(
            set(&c, SAMPLE, MAIN, Value::Codec, "1"),
            SAMPLE.replacen("<videoEncType>0", "<videoEncType>1", 1)
        );
    }

    #[test]
    fn a_resolution_takes_its_name_and_possible_rates_along() {
        // 25 per second and 3072 kbit/s don't exist at 3840*2160.
        let new = set(
            &sample_choices(),
            SAMPLE,
            MAIN,
            Value::Resolution,
            "3840*2160",
        );
        let want = SAMPLE
            .replace("2560*1440", "3840*2160")
            .replace(">2560<", ">3840<")
            .replace(">1440<", ">2160<")
            .replace(">25<", ">20<")
            .replace(">3072<", ">4096<");
        assert_eq!(new, want);
    }

    #[test]
    fn the_sub_stream_follows_only_when_it_has_to() {
        let new = set(
            &sample_choices(),
            SAMPLE,
            MAIN,
            Value::Resolution,
            "2560*1920",
        );
        let want = SAMPLE
            .replace("2560*1440", "2560*1920")
            .replace(">1440<", ">1920<")
            .replace("640*360", "640*480")
            .replace(">360<", ">480<");
        assert_eq!(new, want);
        // The main stream never follows the sub stream.
        let c = sample_choices();
        assert!(
            c.edits(SAMPLE, SUB, Value::Resolution, "640*480").is_err(),
            "doesn't go with the main stream's"
        );
    }

    #[test]
    fn rates_go_down_rather_than_up() {
        assert_eq!(nearest(15, &[20, 15, 10]), None);
        assert_eq!(nearest(18, &[20, 15, 10]), Some(15));
        assert_eq!(nearest(5, &[20, 15, 10]), Some(10));
        assert_eq!(nearest(5, &[]), None);
        assert_eq!(nearest(0, &[20]), None);
    }

    #[test]
    fn a_camera_that_says_less_gets_fewer_choices() {
        let none = Choices::default();
        for v in [
            Value::Resolution,
            Value::FrameRate,
            Value::Bitrate,
            Value::Codec,
        ] {
            assert!(none.of(SAMPLE, MAIN, v).is_empty());
            // Still shown.
            assert!(get(SAMPLE, MAIN, v).is_some());
        }
        let c = sample_choices();
        // A name of another kind: what to write for a new one isn't known.
        let odd = SAMPLE.replace("2560*1440", "QHD");
        assert!(c.of(&odd, MAIN, Value::Resolution).is_empty());
        assert!(!c.of(&odd, MAIN, Value::Bitrate).is_empty());
        // No name at all: none is added.
        let bare = SAMPLE.replace("<resolutionName>2560*1440</resolutionName>\n", "");
        let new = set(&c, &bare, MAIN, Value::Resolution, "3840*2160");
        assert!(!new.contains("3840*2160") && new.contains(">3840<"));
        // A stream that is off, and a camera without a choice of codec.
        let off = SAMPLE.replace(">640<", ">0<");
        assert_eq!(get(&off, SUB, Value::FrameRate), None);
        let old = SAMPLE.replace("<videoEncType>0</videoEncType>\n", "");
        assert_eq!(get(&old, MAIN, Value::Codec), None);
    }

    #[test]
    fn the_lists_are_read_for_the_right_channel() {
        let table = |name: &str, width, height| EncodeTable {
            name: name.into(),
            resolution: StreamResolution { width, height },
            framerate_table: "15, 10".into(),
            bitrate_table: "1024,2048".into(),
            ..Default::default()
        };
        let info = |channel_bits, width, height| StreamInfo {
            channel_bits,
            encode_tables: vec![table(MAIN, width, height), table(SUB, 640, 360)],
        };
        let list = StreamInfoList {
            stream_infos: vec![info(0b101, 1920, 1080), info(0b010, 2560, 1440)],
        };
        let support = Support {
            items: vec![SupportItem {
                chn_id: 2,
                encoder_select: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sizes = |ch| {
            let c = Choices::new(&list, Some(&support), ch);
            let sizes: Vec<_> = c
                .pairs
                .iter()
                .map(|p| p.main.as_ref().unwrap().size)
                .collect();
            (sizes, c.codec)
        };
        assert_eq!(sizes(0), (vec![(1920, 1080)], false));
        assert_eq!(sizes(1), (vec![(2560, 1440)], false));
        assert_eq!(sizes(2), (vec![(1920, 1080)], true));
        assert_eq!(sizes(3), (vec![], false));
        assert_eq!(sizes(40), (vec![], false));
        let c = Choices::new(&list, None, 0);
        assert_eq!(c.pairs[0].sub.as_ref().unwrap().frame_rates, [15, 10]);
    }
}

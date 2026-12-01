//! How the sidebar groups cameras.
//!
//! - **One group per NVR** (a device with several channels), headed by the device: its
//!   status, and its right-click menu (sign in, sign out, remove).
//! - **Devices**: single-camera devices (an E1 Pro, a doorbell) together, one row each,
//!   the row being the device and its camera at once.
//! - **Files**: recordings replayed with `--file`.
//!
//! This module only decides the shape; `app.rs` draws it.

use serde::{Deserialize, Serialize};

/// Which groups are folded, saved with the settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Groups {
    /// Folded groups, by [`SectionId::key`].
    pub collapsed: Vec<String>,
}

impl Groups {
    pub fn is_collapsed(&self, id: &SectionId) -> bool {
        self.collapsed.contains(&id.key())
    }

    pub fn toggle_collapsed(&mut self, id: &SectionId) {
        let k = id.key();
        if let Some(i) = self.collapsed.iter().position(|c| *c == k) {
            self.collapsed.remove(i);
        } else {
            self.collapsed.push(k);
        }
    }
}

/// A device as the sidebar sees it.
pub struct DeviceIn {
    pub prefix: String,
    /// Signed in, with these cameras (key, name); else not.
    pub cameras: Option<Vec<(String, String)>>,
    /// Channels it had when last signed in (0: never seen, or saved by an older version).
    pub channel_count: usize,
}

impl DeviceIn {
    /// A single-camera device (listed under Devices rather than as a group of its own).
    pub fn standalone(&self) -> bool {
        match &self.cameras {
            Some(c) => c.len() == 1,
            None => self.channel_count == 1,
        }
    }
}

/// Which section, for folding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionId {
    /// An NVR, by key prefix.
    Device(String),
    Devices,
    Files,
}

impl SectionId {
    pub fn key(&self) -> String {
        match self {
            SectionId::Device(p) => format!("device:{p}"),
            SectionId::Devices => "devices".into(),
            SectionId::Files => "files".into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Header {
    /// An NVR: index into the devices given to [`layout`].
    Device(usize),
    Devices,
    Files,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Row {
    /// A camera (key, name).
    Camera { key: String, name: String },
    /// A single-camera device (index into the devices).
    Device(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Section {
    pub id: SectionId,
    pub header: Header,
    pub rows: Vec<Row>,
}

/// The sidebar's sections. `devices` in display order; `files`: (key, name).
pub fn layout(devices: &[DeviceIn], files: &[(String, String)]) -> Vec<Section> {
    let mut out = Vec::new();
    let mut standalone = Vec::new();
    for (i, d) in devices.iter().enumerate() {
        if d.standalone() {
            standalone.push(Row::Device(i));
            continue;
        }
        let rows = d
            .cameras
            .iter()
            .flatten()
            .map(|(k, n)| Row::Camera {
                key: k.clone(),
                name: n.clone(),
            })
            .collect();
        out.push(Section {
            id: SectionId::Device(d.prefix.clone()),
            header: Header::Device(i),
            rows,
        });
    }
    if !standalone.is_empty() {
        out.push(Section {
            id: SectionId::Devices,
            header: Header::Devices,
            rows: standalone,
        });
    }
    if !files.is_empty() {
        out.push(Section {
            id: SectionId::Files,
            header: Header::Files,
            rows: files
                .iter()
                .map(|(k, n)| Row::Camera {
                    key: k.clone(),
                    name: n.clone(),
                })
                .collect(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvr(prefix: &str, n: usize) -> DeviceIn {
        DeviceIn {
            prefix: prefix.into(),
            cameras: Some(
                (0..n)
                    .map(|c| (format!("{prefix}ch{c}"), format!("Cam {c}")))
                    .collect(),
            ),
            channel_count: n,
        }
    }

    fn signed_out(prefix: &str, count: usize) -> DeviceIn {
        DeviceIn {
            prefix: prefix.into(),
            cameras: None,
            channel_count: count,
        }
    }

    #[test]
    fn nvrs_get_groups_and_single_cameras_share_devices() {
        let devs = [
            nvr("a:9000/", 3),
            nvr("b:9000/", 1),
            signed_out("c:9000/", 1),
            signed_out("d:9000/", 0),
        ];
        let s = layout(&devs, &[]);
        let ids: Vec<_> = s.iter().map(|s| s.id.clone()).collect();
        assert_eq!(
            ids,
            [
                SectionId::Device("a:9000/".into()),
                // Never seen: its own group (it may be an NVR).
                SectionId::Device("d:9000/".into()),
                SectionId::Devices,
            ]
        );
        assert_eq!(s[0].rows.len(), 3);
        assert!(s[1].rows.is_empty());
        assert_eq!(s[2].rows, [Row::Device(1), Row::Device(2)]);
    }

    #[test]
    fn folding() {
        let mut g = Groups::default();
        let id = SectionId::Device("a:9000/".into());
        g.toggle_collapsed(&id);
        assert!(g.is_collapsed(&id));
        assert!(!g.is_collapsed(&SectionId::Devices));
        g.toggle_collapsed(&id);
        assert!(g.collapsed.is_empty());
    }

    #[test]
    fn files_last() {
        let s = layout(&[], &[("f0".into(), "Clip".into())]);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].header, Header::Files);
    }
}

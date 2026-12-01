//! How the sidebar groups cameras.
//!
//! - **Custom groups** the user names and fills ("Outside", "Garage"), first.
//! - **One group per NVR** (a device with several channels), headed by the device: its
//!   status, and its right-click menu (sign in, sign out, remove).
//! - **Devices**: single-camera devices (an E1 Pro, a doorbell) together, one row each,
//!   the row being the device and its camera at once.
//! - **Files**: recordings replayed with `--file`.
//!
//! A camera in a custom group leaves its NVR's list. A single-camera device keeps its row
//! under Devices (that row is how it is signed in and out) and notes the group.
//!
//! This module only decides the shape; `app.rs` draws it.

use serde::{Deserialize, Serialize};

/// Custom groups and which groups are folded, saved with the settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Groups {
    pub custom: Vec<CustomGroup>,
    /// Folded groups, by [`SectionId::key`].
    pub collapsed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomGroup {
    pub name: String,
    pub members: Vec<Member>,
}

/// A camera in a custom group. Its name is kept so the row still reads right while its
/// device is signed out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub key: String,
    pub name: String,
}

impl Groups {
    /// The custom group `key` is in.
    pub fn group_of(&self, key: &str) -> Option<usize> {
        self.custom
            .iter()
            .position(|g| g.members.iter().any(|m| m.key == key))
    }

    /// Move a camera into group `to` (out of any other).
    pub fn move_to(&mut self, key: &str, name: &str, to: usize) {
        if to >= self.custom.len() || self.group_of(key) == Some(to) {
            return;
        }
        self.remove_member(key);
        self.custom[to].members.push(Member {
            key: key.to_owned(),
            name: name.to_owned(),
        });
    }

    /// Take a camera out of its custom group (back to its device's group).
    pub fn remove_member(&mut self, key: &str) {
        for g in &mut self.custom {
            g.members.retain(|m| m.key != key);
        }
    }

    /// Add a group (a unique name: "Outside 2" if "Outside" is taken); returns its index.
    pub fn add(&mut self, name: &str) -> usize {
        let name = self.unique_name(name.trim(), None);
        self.custom.push(CustomGroup {
            name,
            members: Vec::new(),
        });
        self.custom.len() - 1
    }

    pub fn rename(&mut self, i: usize, name: &str) {
        let name = self.unique_name(name.trim(), Some(i));
        if let Some(g) = self.custom.get_mut(i) {
            let old = SectionId::Custom(g.name.clone()).key();
            g.name = name.clone();
            // Stay folded (or not) under the new name.
            for c in &mut self.collapsed {
                if *c == old {
                    *c = SectionId::Custom(name.clone()).key();
                }
            }
        }
    }

    /// Delete a group; its cameras go back to their devices.
    pub fn delete(&mut self, i: usize) {
        if i < self.custom.len() {
            let g = self.custom.remove(i);
            let id = SectionId::Custom(g.name).key();
            self.collapsed.retain(|c| *c != id);
        }
    }

    /// Forget the cameras of a removed device (`prefix`).
    pub fn remove_device(&mut self, prefix: &str) {
        for g in &mut self.custom {
            g.members.retain(|m| !m.key.starts_with(prefix));
        }
    }

    /// Keep members' names current (they show while the device is signed out). Returns
    /// whether anything changed.
    pub fn refresh_names<'a>(&mut self, names: impl Fn(&str) -> Option<&'a str>) -> bool {
        let mut changed = false;
        for m in self.custom.iter_mut().flat_map(|g| g.members.iter_mut()) {
            if let Some(n) = names(&m.key)
                && n != m.name
            {
                m.name = n.to_owned();
                changed = true;
            }
        }
        changed
    }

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

    fn unique_name(&self, wanted: &str, except: Option<usize>) -> String {
        let base = if wanted.is_empty() { "Group" } else { wanted };
        let taken = |n: &str| {
            self.custom
                .iter()
                .enumerate()
                .any(|(i, g)| Some(i) != except && g.name.eq_ignore_ascii_case(n))
        };
        if !taken(base) {
            return base.to_owned();
        }
        (2..)
            .map(|n| format!("{base} {n}"))
            .find(|n| !taken(n))
            .expect("some number is free")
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
    Custom(String),
    /// An NVR, by key prefix.
    Device(String),
    Devices,
    Files,
}

impl SectionId {
    pub fn key(&self) -> String {
        match self {
            SectionId::Custom(n) => format!("group:{n}"),
            SectionId::Device(p) => format!("device:{p}"),
            SectionId::Devices => "devices".into(),
            SectionId::Files => "files".into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Header {
    /// Custom group `i`.
    Custom(usize),
    /// An NVR: index into the devices given to [`layout`].
    Device(usize),
    Devices,
    Files,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Row {
    /// A camera (key, name to show when it isn't available).
    Camera { key: String, name: String },
    /// A single-camera device (index into the devices), and the custom group its camera
    /// is in, if any.
    Device { device: usize, group: Option<usize> },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Section {
    pub id: SectionId,
    pub header: Header,
    pub rows: Vec<Row>,
}

/// The sidebar's sections. `devices` in display order; `files`: (key, name).
pub fn layout(groups: &Groups, devices: &[DeviceIn], files: &[(String, String)]) -> Vec<Section> {
    let mut out = Vec::new();
    for (i, g) in groups.custom.iter().enumerate() {
        out.push(Section {
            id: SectionId::Custom(g.name.clone()),
            header: Header::Custom(i),
            rows: g
                .members
                .iter()
                .map(|m| Row::Camera {
                    key: m.key.clone(),
                    name: m.name.clone(),
                })
                .collect(),
        });
    }
    let mut standalone = Vec::new();
    for (i, d) in devices.iter().enumerate() {
        if d.standalone() {
            let key = d
                .cameras
                .as_ref()
                .and_then(|c| c.first().map(|(k, _)| k.clone()));
            let group = key.and_then(|k| groups.group_of(&k)).or_else(|| {
                // Signed out: whichever of its cameras was put in a group.
                groups
                    .custom
                    .iter()
                    .position(|g| g.members.iter().any(|m| m.key.starts_with(&d.prefix)))
            });
            standalone.push(Row::Device { device: i, group });
            continue;
        }
        let rows = d
            .cameras
            .iter()
            .flatten()
            .filter(|(k, _)| groups.group_of(k).is_none())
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
        let s = layout(&Groups::default(), &devs, &[]);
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
        assert_eq!(
            s[2].rows,
            [
                Row::Device {
                    device: 1,
                    group: None
                },
                Row::Device {
                    device: 2,
                    group: None
                }
            ]
        );
    }

    #[test]
    fn custom_groups_come_first_and_take_cameras_out_of_their_nvr() {
        let mut g = Groups::default();
        let out = g.add("Outside");
        g.move_to("a:9000/ch1", "Cam 1", out);
        g.move_to("b:9000/ch0", "Doorbell", out);
        let devs = [nvr("a:9000/", 3), nvr("b:9000/", 1)];
        let s = layout(&g, &devs, &[]);
        assert_eq!(s[0].header, Header::Custom(0));
        assert_eq!(s[0].rows.len(), 2);
        let nvr_keys: Vec<_> = s[1]
            .rows
            .iter()
            .map(|r| match r {
                Row::Camera { key, .. } => key.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(nvr_keys, ["a:9000/ch0", "a:9000/ch2"]);
        // The single-camera device keeps its row, noting the group.
        assert_eq!(
            s[2].rows,
            [Row::Device {
                device: 1,
                group: Some(0)
            }]
        );
        // Signed out, the group is still found through the key prefix.
        let s = layout(&g, &[nvr("a:9000/", 3), signed_out("b:9000/", 1)], &[]);
        assert_eq!(
            s[2].rows,
            [Row::Device {
                device: 1,
                group: Some(0)
            }]
        );
    }

    #[test]
    fn moving_renaming_and_deleting() {
        let mut g = Groups::default();
        assert_eq!(g.add("Outside"), 0);
        assert_eq!(g.add("outside"), 1);
        assert_eq!(g.custom[1].name, "outside 2");
        assert_eq!(g.add("  "), 2);
        assert_eq!(g.custom[2].name, "Group");
        g.move_to("k", "K", 0);
        g.move_to("k", "K", 1);
        assert_eq!(g.group_of("k"), Some(1));
        assert!(g.custom[0].members.is_empty());
        g.toggle_collapsed(&SectionId::Custom("outside 2".into()));
        g.rename(1, "Garage");
        assert!(g.is_collapsed(&SectionId::Custom("Garage".into())));
        g.rename(1, "OUTSIDE");
        assert_eq!(g.custom[1].name, "OUTSIDE 2");
        g.delete(1);
        assert_eq!(g.group_of("k"), None);
        assert!(g.collapsed.is_empty());
        g.move_to("k", "K", 7); // no such group: ignored
        assert_eq!(g.group_of("k"), None);
    }

    #[test]
    fn names_refresh_and_removed_devices_leave_groups() {
        let mut g = Groups::default();
        g.add("G");
        g.move_to("a:9000/ch0", "Channel 1", 0);
        g.move_to("b:9000/ch0", "Cam", 0);
        assert!(g.refresh_names(|k| (k == "a:9000/ch0").then_some("Porch")));
        assert_eq!(g.custom[0].members[0].name, "Porch");
        assert!(!g.refresh_names(|k| (k == "a:9000/ch0").then_some("Porch")));
        g.remove_device("a:9000/");
        assert_eq!(g.custom[0].members.len(), 1);
    }

    #[test]
    fn files_last() {
        let s = layout(&Groups::default(), &[], &[("f0".into(), "Clip".into())]);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].header, Header::Files);
    }
}

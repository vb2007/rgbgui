//! The key-grid (DKS) editor's state in the glue: the key picked and its staged cells. Kept
//! here, not in the widget, which is rebuilt with its device's rows (after a refused write).

use crate::{Control, GridEdit};
use rgbgui::model::Value;
use rgbgui::worker::{Status, Update};
use slint::{Model, ModelRc, VecModel};

#[derive(Default)]
pub struct GridState {
    device: String,
    control: String,
    key: Option<usize>,
    /// Option indices, row-major; -1 for a cell the device can't report.
    cells: Vec<i32>,
    dirty: bool,
    /// The number of the Apply in flight, until its device's reply: the staged cells stay
    /// until the device has taken them, and are kept if it refuses.
    applying: Option<u64>,
    /// The last Apply of this key failed: the device may hold its cells, not the ones it reports.
    unsure: bool,
}

/// The cells of `key` in a key-grid control, as the device reports them.
fn cells_of(control: &Control, key: usize) -> Vec<i32> {
    let n = control.grid_rows.row_count() * control.grid_cols.row_count();
    (key * n..(key + 1) * n)
        .map(|i| control.cells.row_data(i).unwrap_or(-1))
        .collect()
}

impl GridState {
    /// Picks `key` of `control`, starting from what the device holds; not over staged edits
    /// (the UI disables picking then).
    pub fn pick(&mut self, device: &str, control: &Control, key: usize) {
        if self.dirty || self.applying.is_some() || key >= control.keys.row_count() {
            return;
        }
        self.unsure &= (self.device.as_str(), self.control.as_str(), self.key)
            == (device, control.id.as_str(), Some(key));
        self.device = device.into();
        self.control = control.id.to_string();
        self.key = Some(key);
        self.cells = cells_of(control, key);
    }

    /// Shows what the device now holds, unless an Apply is in flight. Staged cells stay; a
    /// cell still unknown takes the device's value once it has one (a key entering DKS
    /// reports its starting grid), so Apply doesn't write it as the first choice.
    pub fn follow(&mut self, control: &Control) {
        let Some(key) = self.key.filter(|_| self.applying.is_none()) else {
            return;
        };
        let now = cells_of(control, key);
        if self.dirty {
            for (cell, device) in self.cells.iter_mut().zip(now) {
                if *cell < 0 {
                    *cell = device;
                }
            }
        } else {
            self.cells = now;
        }
    }

    /// Stages a cell. Cells changed back to what the device holds are no edit any more (#1119),
    /// unless it may hold others.
    pub fn set(&mut self, control: &Control, cell: usize, option: i32) {
        let Some(key) = self.key.filter(|_| self.applying.is_none()) else {
            return;
        };
        if let Some(c) = self.cells.get_mut(cell).filter(|c| **c != option) {
            *c = option;
            self.dirty = self.unsure || self.cells != cells_of(control, key);
        }
    }

    /// What Apply sends: (device, control, value). A cell still unknown is written as its
    /// column's first allowed option (None on the AK820): the device takes whole keys.
    pub fn apply(&self, control: &Control) -> Option<(String, String, Value)> {
        let key = self.key.filter(|_| self.applying.is_none())?;
        let cols = control.grid_cols.row_count().max(1);
        let cells = self.cells.iter().enumerate().map(|(i, &v)| {
            let first = control
                .grid_allowed
                .row_data(i % cols)
                .and_then(|allowed| allowed.row_data(0))
                .unwrap_or(0);
            u8::try_from(if v < 0 { first } else { v }).unwrap_or(0)
        });
        let value = Value::KeyGrid(key, cells.collect());
        Some((self.device.clone(), self.control.clone(), value))
    }

    /// The Apply went out as command `seq`.
    pub fn sending(&mut self, seq: u64) {
        self.applying = Some(seq);
    }

    /// Settles an Apply once its device's reply has come: taken, the editor follows the
    /// device again; refused, the staged cells stay for another try (the banner says why).
    /// An earlier reply settles nothing.
    pub fn observe(&mut self, update: &Update) {
        let Update::Device(d) = update else { return };
        let Some(seq) = self.applying else { return };
        if d.id != self.device || d.seq < seq {
            return;
        }
        self.applying = None;
        match d.status {
            Status::Ok => (self.dirty, self.unsure) = (false, false),
            Status::Refused(_) => {} // nothing was written
            _ => self.unsure = true,
        }
    }

    /// Not while an Apply is in flight (its button is disabled then, but one that kept the
    /// focus can still fire): the reply decides what the cells become.
    pub fn discard(&mut self, control: &Control) {
        if self.applying.is_some() {
            return;
        }
        (self.dirty, self.unsure) = (false, false);
        self.follow(control);
    }

    pub fn view(&self) -> GridEdit {
        GridEdit {
            device: self.device.as_str().into(),
            control: self.control.as_str().into(),
            key: self.key.map_or(-1, |k| k as i32),
            cells: ModelRc::new(VecModel::from(self.cells.clone())),
            dirty: self.dirty,
            applying: self.applying.is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Key;

    fn control() -> Control {
        let names = |n: &[&str]| {
            ModelRc::new(VecModel::from(
                n.iter()
                    .map(|s| slint::SharedString::from(*s))
                    .collect::<Vec<_>>(),
            ))
        };
        let allowed: Vec<ModelRc<i32>> = vec![
            ModelRc::new(VecModel::from(vec![0, 1, 2])),
            // a column whose first allowed option isn't 0
            ModelRc::new(VecModel::from(vec![1, 2])),
        ];
        Control {
            id: "dks".into(),
            keys: ModelRc::new(VecModel::from(vec![Key::default(), Key::default()])),
            grid_rows: names(&["Row 1"]),
            grid_cols: names(&["Press", "Release"]),
            grid_allowed: ModelRc::new(VecModel::from(allowed)),
            // key 0 unknown, key 1 = [2, 1]
            cells: ModelRc::new(VecModel::from(vec![-1, -1, 2, 1])),
            ..Default::default()
        }
    }

    #[test]
    fn a_picked_key_stages_edits_and_writes_unknown_cells_as_the_first_allowed() {
        let c = control();
        let mut s = GridState::default();
        s.pick("d", &c, 0);
        assert_eq!(s.view().cells.iter().collect::<Vec<_>>(), [-1, -1]);
        s.set(&c, 0, 2);
        assert!(s.view().dirty);
        // the unknown cell goes out as its column's first allowed option, 1
        assert_eq!(s.apply(&c).unwrap().2, Value::KeyGrid(0, vec![2, 1]));
        // no other key while edits are staged
        s.pick("d", &c, 1);
        assert_eq!(s.view().key, 0);
        s.discard(&c);
        assert!(!s.view().dirty);
        s.pick("d", &c, 1);
        assert_eq!(s.view().cells.iter().collect::<Vec<_>>(), [2, 1]);
    }

    fn reply(seq: u64, status: Status) -> Update {
        Update::Device(rgbgui::worker::DeviceState {
            id: "d".into(),
            name: "D".into(),
            kind: rgbgui::model::DeviceKind::Keyboard,
            status,
            unsent: false,
            unsaved: None,
            controls: vec![],
            seq,
            version: 0,
        })
    }

    /// From the #174 review: the staged cells stay until the device has taken them. An
    /// earlier reply settles nothing, a refusal keeps them, and only the Apply's own reply
    /// lets the editor follow the device again.
    #[test]
    fn an_apply_settles_on_its_reply_and_a_refusal_keeps_the_cells() {
        let c = control();
        let mut s = GridState::default();
        s.pick("d", &c, 1);
        s.set(&c, 0, 0);
        let staged = s.view().cells.iter().collect::<Vec<_>>();
        s.sending(5);
        assert!(s.view().applying);
        s.set(&c, 1, 2);
        assert!(
            s.apply(&c).is_none(),
            "a second Apply while one is in flight"
        );
        s.observe(&reply(4, Status::Ok)); // an earlier reply
        s.follow(&c); // the device still holds the old cells
        assert_eq!(
            s.view().cells.iter().collect::<Vec<_>>(),
            staged,
            "reverted by an earlier reply"
        );
        s.observe(&reply(
            5,
            Status::Error("set the key's mode to DKS first".into()),
        ));
        let v = s.view();
        assert!(!v.applying && v.dirty, "a refusal dropped the edits");
        s.follow(&c);
        assert_eq!(s.view().cells.iter().collect::<Vec<_>>(), staged);
        s.sending(6);
        s.observe(&reply(6, Status::Ok));
        assert!(!s.view().dirty);
        s.follow(&c); // now it shows the device again
        assert_eq!(s.view().cells.iter().collect::<Vec<_>>(), [2, 1]);
    }

    /// From the #157 review: cells staged on an unknown key, which the device then reports
    /// (its mode set to DKS seeds a grid), keep the staged cells and fill in the rest.
    #[test]
    fn staged_cells_stay_and_unknown_ones_fill_in_from_the_device() {
        let mut c = control();
        let mut s = GridState::default();
        s.pick("d", &c, 0);
        s.set(&c, 0, 0);
        c.cells = ModelRc::new(VecModel::from(vec![2, 1, 2, 1])); // key 0 now known
        s.follow(&c);
        let v = s.view();
        assert!(v.dirty);
        assert_eq!(v.cells.iter().collect::<Vec<_>>(), [0, 1]);
        assert_eq!(s.apply(&c).unwrap().2, Value::KeyGrid(0, vec![0, 1]));
    }

    #[test]
    fn cells_changed_back_by_hand_are_no_edit() {
        let mut c = control();
        let mut s = GridState::default();
        s.pick("d", &c, 1);
        s.set(&c, 0, 0);
        assert!(s.view().dirty);
        s.set(&c, 0, 2);
        assert!(!s.view().dirty);
        // a refused Apply that left other cells on the device: the old ones are an edit now
        s.set(&c, 0, 0);
        s.sending(5);
        s.observe(&reply(5, Status::Error("cut off".into())));
        c.cells = ModelRc::new(VecModel::from(vec![-1, -1, 0, 0]));
        s.set(&c, 0, 2);
        assert!(s.view().dirty);
    }

    /// After an Apply that failed the device may hold the new cells, whatever the page shows (#1169).
    #[test]
    fn cells_changed_back_after_a_failed_apply_stay_an_edit() {
        let c = control();
        let mut s = GridState::default();
        s.pick("d", &c, 1);
        // applies another cell, sets it back after the reply, and says whether that's an edit
        let back = |s: &mut GridState, status: Status| {
            s.set(&c, 0, 0);
            s.sending(5);
            s.observe(&reply(5, status));
            s.follow(&c);
            s.set(&c, 0, 0);
            s.set(&c, 0, 2);
            s.view().dirty
        };
        let refused = || Status::Refused("no".into());
        assert!(!back(&mut s, refused()), "nothing was written");
        for failed in [
            Status::Error("cut off".into()),
            Status::PermissionDenied("no".into()),
            Status::Disconnected,
        ] {
            assert!(back(&mut s, failed));
            assert!(back(&mut s, refused()), "a refusal repairs nothing");
            assert!(!back(&mut s, Status::Ok), "applied since");
        }
        assert!(back(&mut s, Status::Error("cut off".into())));
        s.discard(&c);
        assert!(!back(&mut s, refused()), "discarded");
        // failed without an edit, then another key
        s.sending(5);
        s.observe(&reply(5, Status::Error("cut off".into())));
        s.pick("d", &c, 0);
        s.pick("d", &c, 1);
        assert!(!back(&mut s, refused()), "another key was picked");
    }

    #[test]
    fn discard_waits_for_an_apply_in_flight() {
        let c = control();
        let mut s = GridState::default();
        s.pick("d", &c, 1);
        s.set(&c, 0, 0);
        s.sending(5);
        s.discard(&c);
        assert!(s.view().dirty && s.view().applying, "discarded mid-Apply");
    }
}

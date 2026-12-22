//! The key-grid (DKS) editor's state in the glue: the key picked and its staged cells. Kept
//! here, not in the widget, which is rebuilt with its device's rows (after a refused write).

use crate::{Control, GridEdit};
use rgbgui::model::Value;
use slint::{Model, ModelRc, VecModel};

#[derive(Default)]
pub struct GridState {
    device: String,
    control: String,
    key: Option<usize>,
    /// Option indices, row-major; -1 for a cell the device can't report.
    cells: Vec<i32>,
    dirty: bool,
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
        if self.dirty || key >= control.keys.row_count() {
            return;
        }
        self.device = device.into();
        self.control = control.id.to_string();
        self.key = Some(key);
        self.cells = cells_of(control, key);
    }

    /// With nothing staged, shows what the device now holds.
    pub fn follow(&mut self, control: &Control) {
        if let Some(key) = self.key.filter(|_| !self.dirty) {
            self.cells = cells_of(control, key);
        }
    }

    pub fn set(&mut self, cell: usize, option: i32) {
        if let Some(c) = self.cells.get_mut(cell) {
            self.dirty |= *c != option;
            *c = option;
        }
    }

    /// What Apply sends: (device, control, value). A cell still unknown is written as its
    /// column's first allowed option (None on the AK820): the device takes whole keys.
    pub fn apply(&self, control: &Control) -> Option<(String, String, Value)> {
        let key = self.key?;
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

    /// The staged cells went out: from now on the editor follows the device again.
    pub fn applied(&mut self) {
        self.dirty = false;
    }

    pub fn discard(&mut self, control: &Control) {
        self.dirty = false;
        self.follow(control);
    }

    pub fn view(&self) -> GridEdit {
        GridEdit {
            device: self.device.as_str().into(),
            control: self.control.as_str().into(),
            key: self.key.map_or(-1, |k| k as i32),
            cells: ModelRc::new(VecModel::from(self.cells.clone())),
            dirty: self.dirty,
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
            ModelRc::new(VecModel::from(vec![0, 1])),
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
        s.set(0, 2);
        assert!(s.view().dirty);
        assert_eq!(s.apply(&c).unwrap().2, Value::KeyGrid(0, vec![2, 0]));
        // no other key while edits are staged
        s.pick("d", &c, 1);
        assert_eq!(s.view().key, 0);
        s.discard(&c);
        assert!(!s.view().dirty);
        s.pick("d", &c, 1);
        assert_eq!(s.view().cells.iter().collect::<Vec<_>>(), [2, 1]);
    }
}

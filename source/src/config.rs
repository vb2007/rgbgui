//! Per-device calibration that the hardware can't store or report (ARGB LED count, colour
//! order), kept across runs in `$XDG_CONFIG_HOME/rgbgui/calibration.conf`. Calibration only:
//! no lighting profiles.
//!
//! A driver calls `load(&id)` when it creates its device and `save(&id, &settings)` when the
//! user changes a calibration value. The file is one section per device id:
//!
//! ```text
//! [z790:048d:5702]
//! dled1.count=60
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub type Settings = BTreeMap<String, String>;
type Sections = BTreeMap<String, Settings>;

/// The device's calibration. A missing or unreadable file means no calibration.
pub fn load(device_id: &str) -> Settings {
    path().map(|p| load_from(&p, device_id)).unwrap_or_default()
}

/// Replaces the device's calibration (an empty map removes it) and writes the file atomically.
pub fn save(device_id: &str, settings: &Settings) -> io::Result<()> {
    let path = path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither XDG_CONFIG_HOME nor HOME is set",
        )
    })?;
    save_to(&path, device_id, settings)
}

fn path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let base = xdg.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(base.join("rgbgui/calibration.conf"))
}

fn load_from(path: &Path, device_id: &str) -> Settings {
    read(path).remove(device_id).unwrap_or_default()
}

fn save_to(path: &Path, device_id: &str, settings: &Settings) -> io::Result<()> {
    check(device_id, settings)?;
    let mut sections = read(path);
    if settings.is_empty() {
        sections.remove(device_id);
    } else {
        sections.insert(device_id.to_string(), settings.clone());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // Write a temp file beside it and rename over it, so a crash leaves the old file or the new one.
    let tmp = dir.join(format!(".calibration.conf.{}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(format(&sections).as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// The whole file, or nothing when it is missing or corrupt.
fn read(path: &Path) -> Sections {
    let Ok(text) = fs::read_to_string(path) else {
        return Sections::new();
    };
    parse(&text).unwrap_or_else(|| {
        eprintln!("{}: unreadable, ignoring saved calibration", path.display());
        Sections::new()
    })
}

fn parse(text: &str) -> Option<Sections> {
    let mut sections = Sections::new();
    let mut current = None;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        if let Some(id) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            sections.entry(id.to_string()).or_default();
            current = Some(id.to_string());
        } else {
            let (key, value) = line.split_once('=')?;
            sections
                .get_mut(current.as_ref()?)?
                .insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    Some(sections)
}

fn format(sections: &Sections) -> String {
    let mut out = String::new();
    for (id, settings) in sections {
        out += &format!("[{id}]\n");
        for (key, value) in settings {
            out += &format!("{key}={value}\n");
        }
        out += "\n";
    }
    out
}

/// Refuses what the format can't round-trip.
fn check(device_id: &str, settings: &Settings) -> io::Result<()> {
    let bad_id = device_id.is_empty()
        || device_id.contains([']', '\n', '\r'])
        || device_id.trim() != device_id;
    let bad_entry = settings.iter().any(|(k, v)| {
        k.is_empty()
            || k.contains(['=', '\n', '\r', '[', '#'])
            || k.trim() != k
            || v.contains(['\n', '\r'])
            || v.trim() != v
    });
    if bad_id || bad_entry {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("calibration for {device_id:?} can't be stored"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgbgui-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn round_trip_keeps_other_devices_and_leaves_no_temp_file() {
        let d = dir("round-trip");
        let path = d.join("rgbgui/calibration.conf");
        assert_eq!(load_from(&path, "z790:048d:5702"), Settings::new());

        let z790 = settings(&[("dled1.count", "60"), ("dled1.order", "GRB")]);
        save_to(&path, "z790:048d:5702", &z790).unwrap();
        save_to(&path, "gpu:i2c", &settings(&[("order", "RGB")])).unwrap();
        assert_eq!(load_from(&path, "z790:048d:5702"), z790);
        assert_eq!(load_from(&path, "gpu:i2c"), settings(&[("order", "RGB")]));

        save_to(&path, "gpu:i2c", &Settings::new()).unwrap();
        assert_eq!(load_from(&path, "gpu:i2c"), Settings::new());
        assert_eq!(load_from(&path, "z790:048d:5702"), z790);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn corrupt_file_means_no_calibration_and_is_replaced_on_save() {
        let d = dir("corrupt");
        let path = d.join("calibration.conf");
        fs::create_dir_all(&d).unwrap();
        fs::write(&path, "count=60\n[z790]\n").unwrap(); // a key before any section
        assert_eq!(load_from(&path, "z790"), Settings::new());
        fs::write(&path, [0xff, 0xfe]).unwrap(); // not UTF-8
        assert_eq!(load_from(&path, "z790"), Settings::new());

        save_to(&path, "z790", &settings(&[("dled1.count", "30")])).unwrap();
        assert_eq!(load_from(&path, "z790"), settings(&[("dled1.count", "30")]));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn values_the_format_cant_hold_are_refused() {
        let path = dir("refused").join("calibration.conf");
        assert!(save_to(&path, "a]b", &settings(&[("k", "v")])).is_err());
        assert!(save_to(&path, "dev", &settings(&[("k=x", "v")])).is_err());
        assert!(save_to(&path, "dev", &settings(&[("k", "two\nlines")])).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn parse_tolerates_comments_blank_lines_and_spaces() {
        let s = parse("# saved by rgbgui\n\n[z790:048d:5702]\n dled1.count = 60 \n").unwrap();
        assert_eq!(s["z790:048d:5702"], settings(&[("dled1.count", "60")]));
    }
}

//! Files in `$XDG_CONFIG_HOME/rgbgui/`, one section per device id unless noted:
//! - `calibration.conf`: what the hardware can't detect or store (for example the ARGB LED
//!   count per header). A driver calls `load(&id)` when it creates its device and
//!   `save(&id, &settings)` when the user changes a calibration value.
//! - `settings.conf` (`SETTINGS`): the settings the worker restores when a device reconnects
//!   (#82), through `load_in` and `save_in`. Each save first copies the old file to
//!   `settings.conf.bak`. Its `[app]` section holds app-level settings, so far `keep_running`
//!   (the tray's "Keep running when the window closes", #231); device ids always contain a
//!   colon, so none can take that name.
//! - `scenes.conf` (`SCENES`): the named scenes saved on the Scenes page (#172), in one
//!   `[scenes]` section of `name=scene` lines, through `try_load_in` and `save_in`, with the same
//!   `.bak`. A file of its own, so a bad hand edit there can't void the restore settings.
//! - `key-modes.conf`: the AK820 MAX keys this app put in a toggle, mod-tap or DKS mode,
//!   which the board can't report back (`devices::ajazz_ak820_max`), through `try_load_in` and
//!   `save_in`.
//!
//! Run one instance at a time: with two, the last save wins.
//! Each file is sections of `key=value` lines:
//!
//! ```text
//! [z790:048d:5702]
//! dled1.count=60
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Serialises every save in the process: each one reads, changes and replaces the whole file,
/// so two at once would drop one device's section.
static SAVING: Mutex<()> = Mutex::new(());
/// Makes each temp file name unique, even within one process.
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

pub type Settings = BTreeMap<String, String>;
type Sections = BTreeMap<String, Settings>;

const CALIBRATION: &str = "calibration.conf";
/// The settings restored on reconnect (#82).
pub const SETTINGS: &str = "settings.conf";

/// The device's calibration. A missing, unreadable or corrupt file means no calibration.
pub fn load(device_id: &str) -> Settings {
    load_in(CALIBRATION, device_id)
}

/// Replaces the device's calibration (an empty map removes it) and writes the file atomically.
/// Errors are `ErrorKind::Other`, so they never read as a missing or forbidden device.
pub fn save(device_id: &str, settings: &Settings) -> io::Result<()> {
    save_with(&file_path(CALIBRATION)?, device_id, settings, false)
}

/// The saved scenes' file (#172).
pub const SCENES: &str = "scenes.conf";

/// Like `load_in`, but a file that can't be read or isn't a settings file is an error
/// instead of an empty section (a missing file is still empty).
pub fn try_load_in(file: &str, device_id: &str) -> io::Result<Settings> {
    let dir = dir().ok_or_else(|| io::Error::other("no absolute XDG_CONFIG_HOME or HOME"))?;
    let path = dir.join(file);
    let mut sections = read(&path).map_err(|e| at(&path, e))?;
    Ok(sections.remove(device_id).unwrap_or_default())
}

fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// `load` from `file` in the config directory.
pub fn load_in(file: &str, device_id: &str) -> Settings {
    dir()
        .map(|d| load_from(&d.join(file), device_id))
        .unwrap_or_default()
}

/// The ids of the sections in `file` that hold `key=value`; none when it can't be read.
pub fn ids_with(file: &str, key: &str, value: &str) -> Vec<String> {
    let sections = file_path(file).and_then(|path| read(&path));
    let sections = sections.unwrap_or_default().into_iter();
    let has = sections.filter(|(_, s)| s.get(key).is_some_and(|v| v == value));
    has.map(|(id, _)| id).collect()
}

/// `save` to `file` in the config directory, after copying the old file to `<file>.bak`
/// (one generation: the file as it was before this save). A failed copy fails the save.
pub fn save_in(file: &str, device_id: &str, settings: &Settings) -> io::Result<()> {
    save_with(&file_path(file)?, device_id, settings, true)
}

pub(crate) fn file_path(file: &str) -> io::Result<PathBuf> {
    dir().map(|d| d.join(file)).ok_or_else(|| {
        io::Error::other(format!(
            "{file} not saved: no absolute XDG_CONFIG_HOME or HOME"
        ))
    })
}

/// The config directory. Unit tests and demo mode (`RGBGUI_MOCK`, which skips the
/// single-instance guard) get a private per-process one instead, so neither can overwrite
/// the user's real files.
fn dir() -> Option<PathBuf> {
    let private = match () {
        _ if cfg!(test) => "test",
        _ if std::env::var_os("RGBGUI_MOCK").is_some() => "demo",
        _ => return user_dir(),
    };
    let pid = std::process::id();
    Some(std::env::temp_dir().join(format!("rgbgui-{private}-config-{pid}/rgbgui")))
}

fn user_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let base = xdg.filter(|p| p.is_absolute()).or_else(|| {
        let home = std::env::home_dir().filter(|p| p.is_absolute())?;
        Some(home.join(".config"))
    })?;
    Some(base.join("rgbgui"))
}

fn load_from(path: &Path, device_id: &str) -> Settings {
    match read(path) {
        Ok(mut sections) => sections.remove(device_id).unwrap_or_default(),
        Err(e) => {
            eprintln!("{}: ignoring it: {e}", path.display());
            Settings::new()
        }
    }
}

#[cfg(test)]
fn save_to(path: &Path, device_id: &str, settings: &Settings) -> io::Result<()> {
    save_with(path, device_id, settings, false)
}

fn save_with(path: &Path, device_id: &str, settings: &Settings, backup: bool) -> io::Result<()> {
    // a panic while holding the lock leaves no half state behind (writes go via rename)
    let _saving = SAVING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_section(path, device_id, settings, backup).map_err(|e| {
        let what = path.file_stem().unwrap_or_default().to_string_lossy();
        io::Error::other(format!("{what} not saved: {}: {e}", path.display()))
    })
}

fn write_section(
    path: &Path,
    device_id: &str,
    settings: &Settings,
    backup: bool,
) -> io::Result<()> {
    check(device_id, settings)?;
    let mut sections = match read(path) {
        Ok(sections) => sections,
        // Corrupt: keep it for the user as .bad instead of overwriting it, then start fresh.
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            // a fresh name each time, so an earlier .bad file is never overwritten
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let bad = path.with_extension(format!("conf.bad.{}", now.as_nanos()));
            fs::rename(path, &bad)?;
            eprintln!("{}: {e}; moved to {}", path.display(), bad.display());
            Sections::new()
        }
        // Unreadable right now (EACCES, EIO): writing would erase the other devices.
        Err(e) => return Err(e),
    };
    if settings.is_empty() {
        sections.remove(device_id);
    } else {
        sections.insert(device_id.to_string(), settings.clone());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    if backup && path.exists() {
        // the file before this save (a corrupt one went to .bad above), one generation only
        let bak = backup_path(path);
        fs::copy(path, &bak)?;
        fs::File::open(&bak)?.sync_all()?;
    }
    // Write a temp file beside it and rename over it, so a crash leaves the old file or the new one.
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.{seq}", std::process::id()));
    let written = fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(format(&sections).as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }
    // Make the renames (this one and any move to .bad) durable. The error is ignored: the
    // file is already replaced, and a failed directory fsync can't be undone here.
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

fn backup_path(path: &Path) -> PathBuf {
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    bak.into()
}

/// The whole file: empty when it doesn't exist, InvalidData when it isn't ours to parse.
fn read(path: &Path) -> io::Result<Sections> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Sections::new()),
        Err(e) => return Err(e), // a non-UTF-8 file is InvalidData too
    };
    parse(&text)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not an rgbgui settings file"))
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
            format!("settings for {device_id:?} can't be stored"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgbgui-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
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

        // values may hold '=', '#' and '[': only keys and ids are restricted
        let z790 = settings(&[("dled1.count", "60"), ("note", "a=b #c [d]")]);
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
    fn corrupt_file_is_ignored_on_load_and_kept_as_bad_on_save() {
        let d = dir("corrupt");
        let path = d.join("calibration.conf");
        let corrupt = "[z790]\ndled1.count=60\nnot a setting\n";
        fs::write(&path, corrupt).unwrap();
        assert_eq!(load_from(&path, "z790"), Settings::new());

        save_to(&path, "gpu", &settings(&[("order", "RGB")])).unwrap();
        let bad_files = || {
            let mut names: Vec<_> = fs::read_dir(&d)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.to_string_lossy().contains("calibration.conf.bad."))
                .collect();
            names.sort();
            names
        };
        assert_eq!(fs::read_to_string(&bad_files()[0]).unwrap(), corrupt);
        assert_eq!(load_from(&path, "gpu"), settings(&[("order", "RGB")]));

        fs::write(&path, [b'[', b'z', b']', b'\n', 0xff, 0xfe]).unwrap(); // not UTF-8
        assert_eq!(load_from(&path, "z"), Settings::new());
        // a second corrupt file gets its own .bad: the first one is kept
        save_to(&path, "gpu", &settings(&[("order", "GRB")])).unwrap();
        assert_eq!(bad_files().len(), 2);
        assert_eq!(fs::read_to_string(&bad_files()[0]).unwrap(), corrupt);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unreadable_file_is_left_alone_and_the_error_is_not_a_device_error() {
        let d = dir("unreadable");
        let path = d.join("calibration.conf");
        save_to(&path, "z790", &settings(&[("dled1.count", "60")])).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            fs::remove_dir_all(&d).unwrap();
            return; // running as root: permissions don't apply
        }
        let err = save_to(&path, "gpu", &settings(&[("order", "RGB")])).unwrap_err();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(
            err.to_string().starts_with("calibration not saved: "),
            "{err}"
        );
        assert_eq!(load_from(&path, "z790"), settings(&[("dled1.count", "60")]));
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn values_the_format_cant_hold_are_refused() {
        let path = dir("refused").join("calibration.conf");
        let refused = [
            ("a]b", "k", "v"),
            ("a\nb", "k", "v"),
            (" dev", "k", "v"),
            ("", "k", "v"),
            ("dev", "k=x", "v"),
            ("dev", "[k", "v"),
            ("dev", "#k", "v"),
            ("dev", "k\nx", "v"),
            ("dev", " k", "v"),
            ("dev", "", "v"),
            ("dev", "k", "two\nlines"),
            ("dev", "k", " v"),
            ("dev", "k", "v "),
        ];
        for (id, key, value) in refused {
            let err = save_to(&path, id, &settings(&[(key, value)])).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "{id:?} {key:?} {value:?}");
        }
        assert!(!path.exists());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn parse_tolerates_comments_blank_lines_and_spaces() {
        let s = parse("# saved by rgbgui\n\n[z790:048d:5702]\n dled1.count = 60 \n").unwrap();
        assert_eq!(s["z790:048d:5702"], settings(&[("dled1.count", "60")]));
    }

    #[test]
    fn ids_with_finds_the_sections_that_hold_a_value() {
        let file = "ids-with-test.conf";
        assert!(ids_with(file, "a", "on").is_empty(), "no file");
        for (id, a) in [("x:1", "on"), ("x:2", "off"), ("x:3", "on")] {
            save_in(file, id, &settings(&[("a", a)])).unwrap();
        }
        assert_eq!(ids_with(file, "a", "on"), ["x:1", "x:3"]);
    }

    #[test]
    fn tests_never_touch_the_users_calibration() {
        let test_path = super::dir().unwrap().join(CALIBRATION);
        assert!(
            test_path.starts_with(std::env::temp_dir()),
            "{}",
            test_path.display()
        );
        let user = user_dir().map(|d| d.join(CALIBRATION));
        assert_ne!(Some(&test_path), user.as_ref());
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            assert!(!test_path.starts_with(xdg));
        }
        // a save through the public API lands in the test file, and the user's file (if any)
        // is byte-for-byte and mtime-for-mtime unchanged
        let before = user
            .as_ref()
            .and_then(|p| Some((fs::read(p).ok()?, fs::metadata(p).ok()?.modified().ok()?)));
        save("test:isolation", &settings(&[("dled1.count", "2")])).unwrap();
        assert_eq!(load("test:isolation"), settings(&[("dled1.count", "2")]));
        let after = user
            .as_ref()
            .and_then(|p| Some((fs::read(p).ok()?, fs::metadata(p).ok()?.modified().ok()?)));
        assert_eq!(before, after);
        save("test:isolation", &Settings::new()).unwrap();
    }

    #[test]
    fn settings_saves_keep_a_backup_of_the_last_file_and_stay_in_the_test_dir() {
        let shared = super::dir().unwrap().join(SETTINGS);
        assert!(
            shared.starts_with(std::env::temp_dir()),
            "{}",
            shared.display()
        );
        // a private file: other tests save to the shared settings.conf in parallel
        let d = dir("backup");
        let path = d.join("settings.conf");
        let one = settings(&[("logo.effect", "choice:Static")]);
        let two = settings(&[("logo.effect", "choice:Off")]);
        save_with(&path, "dev", &one, true).unwrap();
        assert!(
            !d.join("settings.conf.bak").exists(),
            "nothing to back up yet"
        );
        save_with(&path, "dev", &two, true).unwrap();
        assert_eq!(load_from(&path, "dev"), two);
        assert_eq!(load_from(&d.join("settings.conf.bak"), "dev"), one);
        // appended, whatever the extension
        assert_eq!(backup_path(Path::new("a/b.txt")), Path::new("a/b.txt.bak"));
        fs::remove_dir_all(&d).unwrap();
        // save_in keeps one too (other tests share this file, so only its existence is stable)
        save_in(SETTINGS, "test:backup", &one).unwrap();
        save_in(SETTINGS, "test:backup", &Settings::new()).unwrap();
        assert!(backup_path(&shared).exists());
    }

    #[test]
    fn concurrent_saves_of_distinct_devices_all_survive() {
        let d = dir("concurrent");
        let path = d.join("calibration.conf");
        let threads: Vec<_> = (0..16)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        save_to(
                            &path,
                            &format!("dev{t}"),
                            &settings(&[("n", &i.to_string())]),
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        for t in 0..16 {
            assert_eq!(
                load_from(&path, &format!("dev{t}")),
                settings(&[("n", "19")]),
                "dev{t}"
            );
        }
        assert_eq!(
            fs::read_dir(&d).unwrap().count(),
            1,
            "a temp file was left behind"
        );
        fs::remove_dir_all(&d).unwrap();
    }
}

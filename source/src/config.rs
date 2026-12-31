//! Files in `$XDG_CONFIG_HOME/rgbgui/`, one section per device id unless noted:
//! - `calibration.conf`: what the hardware can't detect or store (for example the ARGB LED
//!   count per header). A driver calls `load(&id)` when it creates its device and
//!   `save(&id, &settings)` when the user changes a calibration value.
//! - `settings.conf` (`SETTINGS`): the settings the worker restores when a device reconnects
//!   (#82), through `load_in` and `save_in`. Its `[app]` section holds app-level settings, so far `keep_running`
//!   (the tray's "Keep running when the window closes", #231); device ids always contain a
//!   colon, so none can take that name.
//! - `scenes.conf` (`SCENES`): the named scenes saved on the Scenes page (#172), in one
//!   `[scenes]` section of `name=scene` lines, through `read_in` and `save_in`. A file of its
//!   own, so a bad hand edit there can't void the restore settings. Lines there that can't be
//!   used stay through every save (#405), but of two with the same name only the last does.
//! - `key-modes.conf`: the AK820 MAX keys this app put in a toggle, mod-tap or DKS mode, and in
//!   a section of their own (`<id>/values`) the switch values it last set per key. The board
//!   can't report either back (`devices::ajazz_ak820_max`). Through `try_load_in` and `save_in`.
//! - `sound.conf` (`SOUND`): the headset equalizer done on this PC (`devices::g733_sound`),
//!   through `load_in` and `save_in`.
//!
//! Each save first copies the old file to `<file>.bak`, unless it is empty or damaged. A file
//! that can't be read counts as its `.bak` (not for `try_load_in`), and `notices` tells the
//! user; the next save keeps a damaged one as `<file>.bad.<number>` (#357).
//! A file may be a link (#404): a save replaces its target and never the link. A link whose
//! target is missing counts as a file that can't be read. The copies stay beside the link.
//! Run one instance at a time: with two, the last save wins.
//! Each file is sections of `key=value` lines:
//!
//! ```text
//! [z790:048d:5702]
//! dled1.count=60
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind::NotFound, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Serialises every save in the process: each one reads, changes and replaces the whole file,
/// so two at once would drop one device's section.
static SAVING: Mutex<()> = Mutex::new(());
/// The files that couldn't be read.
static UNREAD: Mutex<BTreeMap<PathBuf, Unread>> = Mutex::new(BTreeMap::new());
/// Makes each temp file name unique, even within one process.
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

const LEFTOVER_AGE: Duration = Duration::from_secs(3600);

/// Why the last change to a section of `SETTINGS` isn't saved, per section, until a save of
/// it works or the user dismisses it (#356). Under `SCENES`, the scenes that can't be used.
static UNSAVED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

struct Unread {
    /// What the user is told, until dismissed.
    notice: Option<String>,
    problem: String,
    /// Its `.bak` was used instead.
    backup: bool,
    /// No copy under a name of its own yet: the next save makes one, even when the file can
    /// be read again by then, because what the app holds didn't come from it.
    keep: bool,
}

pub type Settings = BTreeMap<String, String>;
type Sections = BTreeMap<String, Settings>;

/// The first line of every file a save writes (#1061). Each release's `parse` skips it.
const HEADER: &str = "# Written by RGB GUI. Comments you add here aren't kept.\n";
const CALIBRATION: &str = "calibration.conf";
/// The settings restored on reconnect (#82).
pub const SETTINGS: &str = "settings.conf";

/// The device's calibration. A missing file means no calibration.
pub fn load(device_id: &str) -> Settings {
    load_in(CALIBRATION, device_id)
}

/// Replaces the device's calibration (an empty map removes it) and writes the file atomically.
/// Errors are `ErrorKind::Other`, so they never read as a missing or forbidden device.
pub fn save(device_id: &str, settings: &Settings) -> io::Result<()> {
    save_in(CALIBRATION, device_id, settings)
}

/// The equalizer done on this PC (#311).
pub const SOUND: &str = "sound.conf";

/// The saved scenes' file (#172).
pub const SCENES: &str = "scenes.conf";

/// The section from exactly this file: one that can't be read or isn't a settings file is an
/// error, whatever its `.bak` holds (a missing file is still empty).
pub fn try_load_in(file: &str, device_id: &str) -> io::Result<Settings> {
    let dir = dir().ok_or_else(|| io::Error::other("no absolute XDG_CONFIG_HOME or HOME"))?;
    let path = dir.join(file);
    let mut sections = read(&path).map_err(|e| at(&path, e))?;
    Ok(sections.remove(device_id).unwrap_or_default())
}

fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// `read_in`, with an unreadable file that has no good `.bak` read as an empty section.
pub fn load_in(file: &str, device_id: &str) -> Settings {
    read_in(file, device_id).unwrap_or_default()
}

/// The section from `file` in the config directory, or from its `.bak` when the file can't be
/// read, which `notices` then tells.
pub fn read_in(file: &str, device_id: &str) -> io::Result<Settings> {
    let dir = dir().ok_or_else(|| io::Error::other("no absolute XDG_CONFIG_HOME or HOME"))?;
    read_from(&dir.join(file), device_id)
}

/// `save` to `file` in the config directory, after copying the old file to `<file>.bak`
/// (one generation: the file as it was before this save). A failed copy fails the save.
pub fn save_in(file: &str, device_id: &str, settings: &Settings) -> io::Result<()> {
    save_to(&file_path(file)?, device_id, settings)?;
    if file == SETTINGS {
        dismiss_unsaved(device_id);
    }
    Ok(())
}

/// Tells the user what couldn't be saved in `device_id`'s section of `SETTINGS`.
pub fn note_unsaved(device_id: &str, text: String) {
    unsaved().insert(device_id.into(), text);
}

/// Nothing in this section is unsaved any more.
pub fn dismiss_unsaved(device_id: &str) {
    unsaved().remove(device_id);
}

fn unsaved() -> std::sync::MutexGuard<'static, BTreeMap<String, String>> {
    UNSAVED.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the window tells about files that couldn't be read or saved, a paragraph each, or "".
pub fn notices() -> String {
    let mut notices: Vec<_> = unread().values().filter_map(|u| u.notice.clone()).collect();
    notices.extend(unsaved().values().cloned());
    notices.dedup(); // once, however many devices a full disk stops
    notices.join("\n\n")
}

/// The user has read them.
pub fn dismiss_notices() {
    unread().values_mut().for_each(|u| u.notice = None);
    unsaved().clear();
}

fn unread() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, Unread>> {
    UNREAD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Notes that `path` can't be read, and whether its `.bak` is used instead.
fn note_unread(path: &Path, e: &io::Error, backup: bool) {
    let problem = match e.kind() {
        io::ErrorKind::InvalidData => "is damaged".into(),
        _ => format!("can't be read: {e}"),
    };
    let text = notice(path, &problem, backup, path);
    let mut unread = unread();
    // told once, not at each load
    if unread
        .get(path)
        .is_none_or(|u| !u.keep || u.problem != problem || u.backup != backup)
    {
        eprintln!("rgbgui: {text}");
        let (notice, keep) = (Some(text), true);
        unread.insert(
            path.into(),
            Unread {
                notice,
                problem,
                backup,
                keep,
            },
        );
    }
}

/// What the user is told about `path`, which is `now` there.
fn notice(path: &Path, problem: &str, backup: bool, now: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let what = match &*name {
        CALIBRATION => " (LED strip setup and white balance)",
        SETTINGS => " (settings to restore)",
        SCENES => " (saved scenes)",
        SOUND => " (equalizer)",
        _ => "",
    };
    let instead = match backup {
        true => "RGB GUI uses its backup, which can lack your last change.",
        false => "It has no good backup, so RGB GUI starts without it.",
    };
    let now = now.display();
    format!("{name}{what} {problem}. {instead} You can find the file at {now}")
}

/// Where `file` is: in the config directory.
pub fn file_path(file: &str) -> io::Result<PathBuf> {
    dir().map(|d| d.join(file)).ok_or_else(|| {
        io::Error::other(format!(
            "{file} not saved: no absolute XDG_CONFIG_HOME or HOME"
        ))
    })
}

/// The config directory.
fn dir() -> Option<PathBuf> {
    private_dir("config").or_else(user_dir)
}

/// Unit tests and demo mode (`RGBGUI_MOCK`, which skips the single-instance guard) get a
/// private directory for `what`, so neither can overwrite the user's real files:
/// `rgbgui-demo-config-<pid>-<start>/rgbgui`. Process numbers come round again, and an older
/// run's files would be found, so the process's start time is in it too. Not the clock: a
/// script can read the start time from `/proc/$$/stat`, prepare the directory, and `exec` the
/// program, which keeps both numbers. Another account can read them too, so the program ends
/// when that one made the directory first: its links would lead a save to the user's own files
/// (#612). Never `None` then: that means the user's directory.
pub(crate) fn private_dir(what: &str) -> Option<PathBuf> {
    let private = match () {
        _ if cfg!(test) => "test",
        _ if std::env::var_os("RGBGUI_MOCK").is_some() => "demo",
        _ => return None,
    };
    static RUN: LazyLock<String> = LazyLock::new(|| {
        let stat = fs::read_to_string("/proc/self/stat").unwrap_or_default();
        format!(
            "{}-{}",
            std::process::id(),
            start_time(&stat).unwrap_or("0")
        )
    });
    let dir = std::env::temp_dir().join(format!("rgbgui-{private}-{what}-{}", *RUN));
    // at each call: something may have cleaned /tmp since the last one
    if let Err(e) = private_or_refuse(&dir) {
        eprintln!("rgbgui: {e}");
        std::process::exit(1);
    }
    Some(dir.join("rgbgui"))
}

/// Others may look into a directory that a script prepared, but not write.
fn private_or_refuse(dir: &Path) -> io::Result<()> {
    match crate::instance::own_dir(dir, crate::instance::uid(), 0o022)? {
        true => Ok(()),
        false => Err(io::Error::other(format!(
            "{} is another user's, or others can write to it; not used",
            dir.display()
        ))),
    }
}

/// The start time in `/proc/<pid>/stat`: field 22. Field 2, the program's name in brackets, can
/// have spaces and brackets itself.
fn start_time(stat: &str) -> Option<&str> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)
}

fn user_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let base = xdg.filter(|p| p.is_absolute()).or_else(|| {
        let home = std::env::home_dir().filter(|p| p.is_absolute())?;
        Some(home.join(".config"))
    })?;
    Some(base.join("rgbgui"))
}

fn read_from(path: &Path, device_id: &str) -> io::Result<Settings> {
    let mut sections = read_current(path).or_else(|e| {
        let backup = read_backup(path).unwrap_or_default();
        note_unread(path, &e, backup.is_some());
        backup.ok_or_else(|| at(path, e))
    })?;
    Ok(sections.remove(device_id).unwrap_or_default())
}

fn save_to(path: &Path, device_id: &str, settings: &Settings) -> io::Result<()> {
    // a panic while holding the lock leaves no half state behind (writes go via rename)
    let _saving = SAVING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_section(path, device_id, settings).map_err(|e| {
        let what = path.file_stem().unwrap_or_default().to_string_lossy();
        io::Error::other(format!("{what} not saved: {}: {e}", path.display()))
    })
}

fn write_section(path: &Path, device_id: &str, settings: &Settings) -> io::Result<()> {
    check(device_id, settings)?;
    let file = &behind_link(path)?;
    let mut sections = match read_current(path) {
        Ok(sections) => sections,
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            let backup = read_backup(path)?;
            note_unread(path, &e, backup.is_some());
            backup.unwrap_or_default()
        }
        // Unreadable right now (EACCES, EIO), like a .bak above: writing would erase the
        // other devices.
        Err(e) => return Err(e),
    };
    // The copy of the old file. One that couldn't be read gets a fresh name, so neither a good
    // .bak nor an earlier .bad is overwritten. An empty one isn't worth the .bak's place.
    let keep = unread().get(path).is_some_and(|u| u.keep);
    let copy = if keep {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Some(path.with_extension(format!("conf.bad.{}", now.as_nanos())))
    } else {
        (!sections.is_empty()).then(|| backup_path(path))
    };
    if settings.is_empty() {
        sections.remove(device_id);
    } else {
        sections.insert(device_id.to_string(), settings.clone());
    }
    let dir = |p: &Path| p.parent().unwrap_or(Path::new(".")).to_path_buf();
    fs::create_dir_all(dir(path))?;
    remove_leftovers(path);
    remove_leftovers(file);
    // The new file is whole on the disk before anything is replaced, and the old one stays
    // until the last rename: a crash or a full disk loses neither it nor its .bak.
    let new = write_temp(
        file,
        path,
        (HEADER.to_owned() + &format(&sections)).as_bytes(),
    )?;
    let copy = copy.filter(|_| path.exists());
    let copied = match &copy {
        Some(copy) => fs::read(path).and_then(|old| {
            let copy = &behind_link(copy).map_err(|e| at(copy, e))?;
            put(&write_temp(copy, path, &old)?, copy)
        }),
        None => Ok(()),
    };
    if let Err(e) = copied {
        let _ = fs::remove_file(&new);
        return Err(e);
    }
    put(&new, file)?;
    if let (true, Some(u)) = (keep, unread().get_mut(path)) {
        u.keep = false;
        // no copy: the user moved the file away, so they know where it is
        u.notice = copy.map(|copy| notice(path, &u.problem, u.backup, &copy));
    }
    // Make the renames durable. The error is ignored: the file is already replaced, and a
    // failed directory fsync can't be undone here.
    let _ = fs::File::open(dir(file)).and_then(|d| d.sync_all());
    Ok(())
}

/// The file a save replaces: `path`, or what it links to. An error when that is missing, or may
/// not be written, so a save never puts a file of its own in the link's place.
fn behind_link(path: &Path) -> io::Result<PathBuf> {
    if let Some(e) = broken_link(path) {
        return Err(e);
    }
    if !path.is_symlink() {
        return Ok(path.into());
    }
    let target = fs::canonicalize(path)?;
    if !target.is_file() {
        return Err(io::Error::other("it links to something that isn't a file"));
    }
    // the rename would replace a read-only one all the same; opening it changes nothing
    fs::File::options().append(true).open(&target)?;
    Ok(target)
}

/// Why `path` is missing, when it or a folder above it is a link to nowhere.
fn broken_link(path: &Path) -> Option<io::Error> {
    let link = path
        .ancestors()
        .find(|p| p.is_symlink() && fs::metadata(p).is_err_and(|e| e.kind() == NotFound))?;
    let target = fs::read_link(link).unwrap_or_default();
    let why = format!("it links to {}, which isn't there", target.display());
    Some(io::Error::new(NotFound, why))
}

/// Writes a temp file beside `path`, to be renamed over it, with the rights of `like`.
fn write_temp(path: &Path, like: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}", std::process::id()));
    let written = fs::File::create(&tmp).and_then(|mut file| {
        if let Ok(old) = fs::metadata(like) {
            // not worth failing the save for, on a file system without rights
            let _ = file.set_permissions(old.permissions());
        }
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// Removes the temp files that killed saves of `path` left behind (#406): only those whose
/// process is gone, and which are over an hour old, as another container's process can't be seen.
fn remove_leftovers(path: &Path) {
    let own = format!(
        ".{}",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    let files = path
        .parent()
        .map(fs::read_dir)
        .into_iter()
        .flatten()
        .flatten();
    for file in files.flatten() {
        let name = file.file_name().to_string_lossy().into_owned();
        let mut parts = name.rsplitn(3, '.');
        let mut number = || parts.next()?.parse::<u32>().ok();
        let (Some(_seq), Some(pid)) = (number(), number()) else {
            continue;
        };
        let of = parts.next().and_then(|n| n.strip_prefix(&own));
        let ours = of.is_some_and(|n| matches!(n, "" | ".bak") || n.starts_with(".bad."));
        let gone = !Path::new(&format!("/proc/{pid}")).exists();
        let modified = file.metadata().and_then(|m| m.modified()).ok();
        let age = modified.and_then(|t| t.elapsed().ok()).unwrap_or_default();
        if ours && gone && age > LEFTOVER_AGE {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// Renames a temp file over `path`.
fn put(tmp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(tmp);
    })
}

/// What `path`'s `.bak` holds: nothing when it is missing, empty or damaged itself, an error
/// when it can't be read right now, since it may be good.
fn read_backup(path: &Path) -> io::Result<Option<Sections>> {
    let bak = backup_path(path);
    match read(&bak) {
        Ok(sections) => Ok(Some(sections).filter(|s| !s.is_empty())),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(None),
        Err(e) => Err(at(&bak, e)),
    }
}

/// `read`, but a file that couldn't be read and was then moved away isn't a first start: what
/// the app holds came from the `.bak`, so that counts until a save.
fn read_current(path: &Path) -> io::Result<Sections> {
    let unread = unread().get(path).is_some_and(|u| u.keep);
    match unread && !path.exists() && broken_link(path).is_none() {
        true => Ok(read_backup(path)?.unwrap_or_default()),
        false => read(path),
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    bak.into()
}

/// The whole file: empty when it doesn't exist (an error behind a link to nowhere), InvalidData
/// when it isn't ours to parse.
fn read(path: &Path) -> io::Result<Sections> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == NotFound => {
            return broken_link(path).map_or(Ok(Sections::new()), Err);
        }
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

/// Refuses what the format can't round-trip, and nothing `parse` has read: a line written by
/// hand must not stop every later save.
fn check(device_id: &str, settings: &Settings) -> io::Result<()> {
    let bad_id = device_id.is_empty()
        || device_id.contains([']', '\n', '\r'])
        || device_id.trim() != device_id;
    let section = Sections::from([(device_id.to_string(), settings.clone())]);
    if bad_id || parse(&format(&section)) != Some(section) {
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

    fn load_from(path: &Path, device_id: &str) -> Settings {
        read_from(path, device_id).unwrap_or_default()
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
        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            2,
            "the file and its .bak"
        );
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
            ("dev", "[k", "v]"),
            ("dev", "#k", "v"),
            ("dev", "k\nx", "v"),
            ("dev", " k", "v"),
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
    fn what_was_read_can_be_saved_and_what_was_saved_reads_back() {
        let path = dir("read-back").join("settings.conf");
        let mut seed = 405_u32;
        let mut text = || {
            let mut next = |n: usize| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as usize % n
            };
            let len = next(6);
            (0..len)
                .map(|_| ['a', '=', '[', ']', '#', ' ', '\r', '\n', 'é'][next(9)])
                .collect::<String>()
        };
        let other = settings(&[("b", "2")]);
        let (mut saved, mut refused, mut read) = (0, 0, 0);
        for _ in 0..3000 {
            fs::write(&path, "[other]\nb=2\n").unwrap();
            let one = Settings::from([(text(), text())]);
            match save_to(&path, "dev", &one) {
                Ok(()) => {
                    saved += 1;
                    assert_eq!(load_from(&path, "dev"), one);
                }
                Err(_) => refused += 1,
            }
            assert_eq!(load_from(&path, "other"), other, "{one:?}");

            let by_hand = format!("[dev]\n{}={}\n{}={}\n", text(), text(), text(), text());
            if let Some(mut sections) = parse(&by_hand) {
                read += 1;
                let dev = sections.remove("dev").unwrap();
                save_to(&path, "dev", &dev).unwrap();
                assert_eq!(load_from(&path, "dev"), dev, "{by_hand:?}");
            }
        }
        assert!(
            saved > 100 && refused > 100 && read > 100,
            "{saved} {refused} {read}"
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn each_save_says_once_that_comments_arent_kept() {
        let path = dir("header").join(SCENES);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\n[scenes]\nday=rainbow\n").unwrap();
        let bak = || fs::read_to_string(backup_path(&path)).unwrap();
        for (n, was) in [("1", "# mine\n"), ("2", HEADER), ("3", HEADER)] {
            save_to(&path, "scenes", &settings(&[("n", n)])).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text, format!("{HEADER}[scenes]\nn={n}\n\n"));
            assert!(bak().starts_with(was) && bak().matches('#').count() == 1);
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn parse_tolerates_comments_blank_lines_and_spaces() {
        let s = parse("# saved by rgbgui\n\n[z790:048d:5702]\n dled1.count = 60 \n").unwrap();
        assert_eq!(s["z790:048d:5702"], settings(&[("dled1.count", "60")]));
    }

    #[test]
    fn the_start_time_is_found_behind_any_program_name() {
        let rest: Vec<_> = (4..=52).map(|n| n.to_string()).collect();
        let stat = format!("7 (a) S 1 (b) S {}\n", rest.join(" "));
        assert_eq!(start_time(&stat), Some("22"));
        assert_eq!(start_time(""), None);
        let own = fs::read_to_string("/proc/self/stat").unwrap();
        let run = format!("-{}-{}", std::process::id(), start_time(&own).unwrap());
        let dir = private_dir("config").unwrap();
        assert!(dir.parent().unwrap().to_str().unwrap().ends_with(&run));
    }

    #[test]
    fn a_directory_someone_else_can_write_to_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = dir("planted");
        let mode = |d: &Path, m| fs::set_permissions(d, fs::Permissions::from_mode(m)).unwrap();
        let demo = base.join("demo");
        private_or_refuse(&demo).unwrap();
        let made = fs::metadata(&demo).unwrap().permissions().mode();
        assert_eq!(made & 0o777, 0o700);
        private_or_refuse(&demo).unwrap();
        // a script's own `mkdir`
        mode(&demo, 0o755);
        private_or_refuse(&demo).unwrap();
        for planted in [0o777, 0o775, 0o1777] {
            mode(&demo, planted);
            let e = private_or_refuse(&demo).unwrap_err().to_string();
            assert!(e.contains(demo.to_str().unwrap()), "{e}");
        }
        // a link, even to a private directory
        mode(&demo, 0o700);
        let link = base.join("link");
        symlink(&demo, &link).unwrap();
        assert!(private_or_refuse(&link).is_err());
        // nobody's directory to use, and none can be made
        assert!(private_or_refuse(&base.join("missing/demo")).is_err());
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
        save_to(&path, "dev", &one).unwrap();
        assert!(
            !d.join("settings.conf.bak").exists(),
            "nothing to back up yet"
        );
        save_to(&path, "dev", &two).unwrap();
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
    fn a_damaged_file_counts_as_its_backup_and_every_copy_is_kept() {
        for (file, damaged) in [
            (SETTINGS, "[dev]\nlogo.effect=choice:Static\nlogo.co"),
            (CALIBRATION, "[dev]\nd_led1.leds.cou"),
        ] {
            let d = dir(&format!("damaged-{file}"));
            let path = d.join(file);
            let good = settings(&[("d_led1.leds.count", "60")]);
            save_to(&path, "dev", &good).unwrap();
            save_to(&path, "app", &settings(&[("a", "1")])).unwrap();
            let bak = fs::read_to_string(backup_path(&path)).unwrap();
            fs::write(&path, damaged).unwrap();

            // reading uses the backup, says so and changes no file
            assert_eq!(load_from(&path, "dev"), good);
            let told = |at: &Path| {
                let told = notices();
                let mut lines = told.lines();
                let at = format!("You can find the file at {}", at.display());
                lines.any(|l| {
                    l.starts_with(file) && l.contains("uses its backup") && l.ends_with(&at)
                })
            };
            assert!(told(&path), "{}", notices());
            assert_eq!(fs::read_to_string(&path).unwrap(), damaged);

            // the first save keeps both the damaged file and the backup
            save_to(&path, "app", &settings(&[("a", "2")])).unwrap();
            let bad = fs::read_dir(&d).unwrap().map(|f| f.unwrap().path());
            let bad: Vec<_> = bad
                .filter(|p| p.display().to_string().contains(".bad."))
                .collect();
            assert_eq!(bad.len(), 1);
            assert_eq!(fs::read_to_string(&bad[0]).unwrap(), damaged);
            assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), bak);
            assert!(told(&bad[0]), "{}", notices());

            // and the good settings are in the new file, so later saves can't lose them
            save_to(&path, "app", &settings(&[("a", "3")])).unwrap();
            assert_eq!(load_from(&path, "dev"), good);
            assert_eq!(load_from(&backup_path(&path), "dev"), good);
            fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn a_file_that_can_be_read_again_is_kept_before_a_save_replaces_it() {
        let d = dir("read-again");
        let path = d.join("scenes.conf");
        let two = settings(&[("day", "rainbow"), ("night", "off")]);
        save_to(&path, "scenes", &two).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let loaded = load_from(&path, "scenes");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        if loaded.is_empty() {
            // not as root: the app holds no scenes, and saves the list it has, twice
            for new in ["off", "rainbow"] {
                save_to(&path, "scenes", &settings(&[("new", new)])).unwrap();
            }
            let files = fs::read_dir(&d).unwrap().map(|f| f.unwrap().path());
            let kept = files.filter(|f| load_from(f, "scenes") == two);
            let kept = kept.map(|f| f.display().to_string()).collect::<Vec<_>>();
            assert_eq!(kept.len(), 1, "{kept:?}");
            assert!(notices().contains(&kept[0]), "{}", notices());
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_damaged_file_moved_away_while_the_app_runs_loses_nothing() {
        let d = dir("moved-away");
        let path = d.join("settings.conf");
        fs::write(&path, "damaged").unwrap();
        fs::write(backup_path(&path), "[dev]\na=1\n\n[other]\nb=2\n").unwrap();
        assert_eq!(load_from(&path, "dev"), settings(&[("a", "1")]));
        fs::rename(&path, d.join("mine")).unwrap();
        for v in ["1", "2"] {
            save_to(&path, "app", &settings(&[("x", v)])).unwrap();
            for file in [&path, &backup_path(&path)] {
                assert_eq!(load_from(file, "dev"), settings(&[("a", "1")]), "save {v}");
                assert_eq!(
                    load_from(file, "other"),
                    settings(&[("b", "2")]),
                    "save {v}"
                );
            }
            // no .bad was made, so none is named
            let here = d.display().to_string();
            assert!(!notices().contains(&here), "{}", notices());
        }
        // removed again later: that is a fresh start
        fs::remove_file(&path).unwrap();
        assert_eq!(load_from(&path, "dev"), Settings::new());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_save_is_refused_while_the_backup_of_a_damaged_file_cant_be_read() {
        let d = dir("backup-unread");
        let path = d.join("settings.conf");
        let bak = backup_path(&path);
        fs::write(&path, "damaged").unwrap();
        fs::write(&bak, "[dev]\na=1\n").unwrap();
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o000)).unwrap();
        let new = settings(&[("x", "1")]);
        let saved = save_to(&path, "app", &new);
        let files = fs::read_dir(&d).unwrap().count();
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o600)).unwrap();
        if let Err(e) = saved {
            // not as root: refused, naming the .bak, and nothing changed
            assert!(e.to_string().contains("settings.conf.bak: "), "{e}");
            assert_eq!(
                (files, &*fs::read_to_string(&path).unwrap()),
                (2, "damaged")
            );
            save_to(&path, "app", &new).unwrap();
            assert_eq!(load_from(&path, "dev"), settings(&[("a", "1")]));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_strict_load_never_uses_the_backup() {
        // key-modes.conf: an old copy could be wrong about which keys are in a special mode
        let path = file_path("strict.conf").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "damaged").unwrap();
        fs::write(backup_path(&path), "[dev]\na=1\n").unwrap();
        assert!(try_load_in("strict.conf", "dev").is_err());
        assert!(!notices().contains("strict.conf"), "{}", notices());
        assert_eq!(load_in("strict.conf", "dev"), settings(&[("a", "1")]));
    }

    #[test]
    fn a_save_goes_to_a_links_target_and_the_link_stays() {
        use std::os::unix::fs::symlink;
        let d = dir("link");
        fs::create_dir(d.join("dots")).unwrap();
        let (path, hop) = (d.join("scenes.conf"), d.join("hop"));
        let target = d.join("dots/scenes.conf");
        fs::write(&target, "[dev]\na=1\n\n[other]\nb=2\n").unwrap();
        // a relative link to a link
        symlink("dots/scenes.conf", &hop).unwrap();
        symlink("hop", &path).unwrap();
        for v in ["2", "3"] {
            save_to(&path, "dev", &settings(&[("a", v)])).unwrap();
        }
        assert!(path.is_symlink() && hop.is_symlink() && !target.is_symlink());
        assert_eq!(load_from(&target, "dev"), settings(&[("a", "3")]));
        assert_eq!(load_from(&path, "other"), settings(&[("b", "2")]));
        // the copy is beside the link, and nothing else is in the target's folder
        let bak = backup_path(&path);
        assert_eq!(load_from(&bak, "dev"), settings(&[("a", "2")]));
        assert_eq!(fs::read_dir(d.join("dots")).unwrap().count(), 1);
        // a linked .bak stays a link too
        fs::rename(&bak, d.join("dots/bak")).unwrap();
        symlink("dots/bak", &bak).unwrap();
        save_to(&path, "dev", &settings(&[("a", "4")])).unwrap();
        assert!(bak.is_symlink());
        assert_eq!(load_from(&bak, "dev"), settings(&[("a", "3")]));
        // damaged: the bad copy is beside the link, the new file behind it
        fs::write(&target, "damaged").unwrap();
        assert_eq!(load_from(&path, "dev"), settings(&[("a", "3")]));
        save_to(&path, "dev", &settings(&[("a", "5")])).unwrap();
        assert!(path.is_symlink());
        assert_eq!(load_from(&target, "dev"), settings(&[("a", "5")]));
        assert_eq!(load_from(&target, "other"), settings(&[("b", "2")]));
        assert_eq!(fs::read_dir(d.join("dots")).unwrap().count(), 2);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_link_to_nowhere_counts_as_its_backup_and_is_never_replaced() {
        use std::os::unix::fs::symlink;
        let d = dir("link-nowhere");
        let old = "[dev]\na=1\n\n[other]\nb=2\n";
        let (path, dots) = (d.join("scenes.conf"), d.join("dots"));
        symlink(dots.join("scenes.conf"), &path).unwrap();
        // no backup: empty, but told
        assert_eq!(load_from(&path, "dev"), Settings::new());
        let missing = format!(
            "it links to {}, which isn't there",
            dots.join("scenes.conf").display()
        );
        let told = |end: &str| {
            let told = notices();
            told.lines()
                .any(|l| l.contains(&missing) && l.contains(end))
        };
        assert!(told("no good backup"), "{}", notices());
        // the strict read of the key marks never takes it for a first start
        assert!(read(&path).is_err());
        fs::write(backup_path(&path), old).unwrap();
        assert_eq!(load_from(&path, "dev"), settings(&[("a", "1")]));
        assert!(told("uses its backup"), "{}", notices());
        let e = save_to(&path, "dev", &settings(&[("a", "3")])).unwrap_err();
        assert!(e.to_string().contains(&missing), "{e}");
        assert!(path.is_symlink());
        assert_eq!(
            fs::read_dir(&d).unwrap().count(),
            2,
            "the link and its .bak"
        );
        // the target is back: used again, with a copy of it before the first save
        fs::create_dir(&dots).unwrap();
        fs::write(dots.join("scenes.conf"), old.replace("b=2", "b=3")).unwrap();
        save_to(&path, "dev", &settings(&[("a", "3")])).unwrap();
        assert!(path.is_symlink());
        assert_eq!(
            load_from(&dots.join("scenes.conf"), "dev"),
            settings(&[("a", "3")])
        );
        assert_eq!(load_from(&path, "other"), settings(&[("b", "3")]));
        assert_eq!(
            fs::read_dir(&d).unwrap().count(),
            4,
            "and dots and the .bad copy"
        );

        // a linked folder that isn't there
        symlink(d.join("gone"), d.join("folder")).unwrap();
        let path = d.join("folder/sound.conf");
        assert!(read_from(&path, "dev").is_err());
        assert!(notices().contains(&format!("links to {}, which", d.join("gone").display())));
        assert!(save_to(&path, "dev", &settings(&[("a", "1")])).is_err());
        assert!(d.join("folder").is_symlink());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_link_that_loops_or_to_a_file_without_rights_is_told_and_left_alone() {
        use std::os::unix::fs::symlink;
        let d = dir("link-no-rights");
        let new = settings(&[("a", "2")]);
        let looped = d.join("loop.conf");
        symlink("loop.conf", &looped).unwrap();
        assert!(read_from(&looped, "dev").is_err());
        assert!(
            notices().contains("loop.conf can't be read"),
            "{}",
            notices()
        );
        assert!(save_to(&looped, "dev", &new).is_err());
        assert!(looped.is_symlink());
        // a device or a folder is never replaced
        let odd = d.join("odd.conf");
        symlink(&d, &odd).unwrap();
        let e = save_to(&odd, "dev", &new).unwrap_err();
        assert!(e.to_string().contains("isn't a file"), "{e}");

        let (path, dots) = (d.join("sound.conf"), d.join("dots"));
        let target = dots.join("sound.conf");
        fs::create_dir(&dots).unwrap();
        fs::write(&target, "[dev]\na=1\n").unwrap();
        symlink(&target, &path).unwrap();
        let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        // the file can't be written, then not read either, then its folder can't be written
        for (file, folder) in [(0o400, 0o700), (0o000, 0o700), (0o600, 0o500)] {
            mode(&target, file);
            mode(&dots, folder);
            let saved = save_to(&path, "dev", &new);
            mode(&dots, 0o700);
            mode(&target, 0o600);
            assert!(path.is_symlink());
            if saved.is_err() {
                // not as root, whom permissions don't stop
                assert_eq!(fs::read_to_string(&target).unwrap(), "[dev]\na=1\n");
                assert_eq!(fs::read_dir(&dots).unwrap().count(), 1);
                assert!(!backup_path(&path).exists());
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_save_removes_only_old_temp_files_of_processes_that_are_gone() {
        let d = dir("leftovers");
        let path = d.join("settings.conf");
        fs::create_dir(d.join("dots")).unwrap();
        std::os::unix::fs::symlink("dots/mine", &path).unwrap();
        let gone = u32::MAX; // over any pid the kernel gives
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        let put = |name: String, modified| {
            let file = fs::File::create(d.join(&name)).unwrap();
            file.set_modified(modified).unwrap();
            name
        };
        let leftovers = [
            format!(".settings.conf.{gone}.0"),
            format!(".settings.conf.bak.{gone}.17"),
            format!(".settings.conf.bad.1798120506822294763.{gone}.2"),
            format!("dots/.mine.{gone}.3"),
        ]
        .map(|n| put(n, old));
        let kept = [
            format!(".settings.conf.{}.900", std::process::id()), // runs
            ".settings.conf.1.0".into(),                          // runs, as another user
            format!(".scenes.conf.{gone}.0"),                     // a save of scenes.conf's
            format!(".settings.conf.old.{gone}.0"),               // not ours
            format!("settings.conf.{gone}.0"),
            ".settings.conf.swp".into(),
            "settings.conf.bad.1798120506822294763".into(),
            "dots/mine".into(),
        ]
        .map(|n| put(n, old));
        let new = put(
            format!(".settings.conf.{gone}.1"),
            std::time::SystemTime::now(),
        );
        save_to(&path, "dev", &settings(&[("a", "1")])).unwrap();
        for name in leftovers {
            assert!(!d.join(&name).exists(), "{name} is still there");
        }
        for name in kept.iter().chain([&new]) {
            assert!(d.join(name).exists(), "{name} is gone");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_save_keeps_the_files_rights_and_gives_them_to_its_copies() {
        let d = dir("rights");
        let path = d.join("settings.conf");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        save_to(&path, "dev", &settings(&[("a", "1")])).unwrap();
        for rights in [0o600, 0o640, 0o644] {
            fs::set_permissions(&path, fs::Permissions::from_mode(rights)).unwrap();
            save_to(&path, "dev", &settings(&[("a", "2")])).unwrap();
            assert_eq!((mode(&path), mode(&backup_path(&path))), (rights, rights));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_failed_save_leaves_the_backup() {
        let d = dir("unsaved-backup");
        let path = d.join("settings.conf");
        for v in ["1", "2"] {
            save_to(&path, "dev", &settings(&[("a", v)])).unwrap();
        }
        fs::set_permissions(&d, fs::Permissions::from_mode(0o500)).unwrap();
        let saved = save_to(&path, "dev", &settings(&[("a", "3")]));
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        if saved.is_err() {
            assert_eq!(load_from(&path, "dev"), settings(&[("a", "2")]));
            assert_eq!(
                load_from(&backup_path(&path), "dev"),
                settings(&[("a", "1")])
            );
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_empty_file_is_no_damage_and_never_replaces_the_backup() {
        // the app itself leaves an empty file when the last section goes
        let d = dir("empty");
        let path = d.join("settings.conf");
        let good = settings(&[("logo.effect", "choice:Static")]);
        save_to(&path, "dev", &good).unwrap();
        save_to(&path, "dev", &Settings::new()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), HEADER);
        assert_eq!(load_from(&path, "dev"), Settings::new());
        save_to(&path, "app", &settings(&[("a", "1")])).unwrap();
        assert_eq!(load_from(&path, "dev"), Settings::new());
        assert_eq!(load_from(&backup_path(&path), "dev"), good);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_save_that_fails_leaves_the_damaged_file_and_the_backup() {
        let d = dir("damaged-unsaved");
        let path = d.join("settings.conf");
        fs::write(&path, "damaged").unwrap();
        fs::write(backup_path(&path), "[dev]\na=1\n").unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o500)).unwrap();
        let saved = save_to(&path, "app", &settings(&[("a", "1")]));
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        if saved.is_err() {
            // not as root, whom permissions don't stop
            assert_eq!(fs::read_to_string(&path).unwrap(), "damaged");
            assert_eq!(load_from(&path, "dev"), settings(&[("a", "1")]));
            assert_eq!(fs::read_dir(&d).unwrap().count(), 2);
        }
        fs::remove_dir_all(&d).unwrap();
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
            2,
            "a temp file was left behind"
        );
        fs::remove_dir_all(&d).unwrap();
    }
}

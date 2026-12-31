//! Device drivers, one file per device.
//!
//! A driver file exports `pub fn probe() -> std::io::Result<Vec<Box<dyn Device>>>`.
//! `probe` finds its devices through sysfs only (`transport::hidraw::find` for VID:PID,
//! `transport::i2c::adapters` for adapter name and PCI id, plus its fixed address) and opens
//! no device node, so detection never talks to hardware. Open the node in `controls` or `set`.
//!
//! To add a driver, add two lines: `pub mod <name>;` and `<name>,` in the `drivers!` list.
//! The modules stay outside the macro so that rustfmt formats their files.
//! On a merge conflict in either list, keep both lines.
//!
//! Tests that touch hardware: a test that only reads may be `#[ignore]`. A test that writes
//! to a device must be `#[ignore]` **and** return early unless `live_write_opt_in` says yes,
//! before it opens anything. `cargo test -- --ignored` runs every ignored test at once, so
//! `#[ignore]` alone doesn't stop a write. Run one write test like this:
//! `RGBGUI_LIVE_WRITE=devices::x::tests::y cargo test devices::x::tests::y -- --exact --ignored`
//! An opted-in test process holds `rgbgui-live.lock` in the runtime directory until it
//! exits, waiting for another live test that holds it, and the app restores no settings
//! meanwhile (#82).

use crate::model::Device;
use crate::transport::hidraw::HidrawNode;
use std::ffi::OsString;
use std::fs::{File, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub mod ajazz_ak820_max;
pub mod fans;
pub mod g502;
pub mod g733;
pub mod g733_sound;
pub mod gigabyte_fusion2;
pub mod gigabyte_rtx4060ti;
pub mod hyperx_dram;
pub mod mock;
pub mod steam_controller;

// the live smoke test for the real hardware (#63); not a driver
#[cfg(test)]
mod smoke;

type Probe = fn() -> io::Result<Vec<Box<dyn Device>>>;

macro_rules! drivers {
    ($($name:ident),* $(,)?) => {
        const PROBES: &[(&str, Probe)] = &[$((stringify!($name), $name::probe)),*];
    };
}

drivers! {
    ajazz_ak820_max,
    fans,
    g502,
    g733,
    g733_sound,
    hyperx_dram,
    mock,
    gigabyte_fusion2,
    steam_controller,
    gigabyte_rtx4060ti,
}

/// The devices of one model with their ids, in port order: the first has the plain `id`, which
/// the saved settings of a single one are under, and each further one has its port added, so
/// a change never reaches another one (#424). Node numbers can differ at every start.
fn unit_ids(id: &str, mut nodes: Vec<HidrawNode>) -> Vec<(String, HidrawNode)> {
    nodes.sort_by(|a, b| a.phys.cmp(&b.phys));
    let ids = nodes.into_iter().enumerate();
    ids.map(|(i, node)| match i {
        0 => (id.to_string(), node),
        _ => (format!("{id}:{}", node.phys), node),
    })
    .collect()
}

/// Set once a live write test was opted in to, and taken once: a second open of the file would
/// wait on this process's own lock.
#[cfg(test)]
static LIVE_LOCK: std::sync::OnceLock<Option<File>> = std::sync::OnceLock::new();

/// True only when `RGBGUI_LIVE_WRITE` names exactly this test (its full path, as
/// `cargo test` prints it). Write tests call it first and return when it says no. When it
/// says yes, the test process holds the live lock until it exits.
#[cfg(test)]
pub fn live_write_opt_in(test: &str) -> bool {
    if !opted_in(std::env::var_os("RGBGUI_LIVE_WRITE").as_deref(), test) {
        eprintln!("{test}: skipped, it writes to hardware; set RGBGUI_LIVE_WRITE={test} to run it");
        return false;
    }
    LIVE_LOCK.get_or_init(|| {
        // without a runtime directory there is no app to keep away either
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(live_lock_path()?)
            .ok()?;
        if file.try_lock().is_err() {
            eprintln!("{test}: waiting for another live hardware test to finish");
            let _ = file.lock();
        }
        Some(file)
    });
    true
}

/// Where drivers save what they're about to overwrite: `$XDG_DATA_HOME/rgbgui/backup`, or
/// `~/.local/share/rgbgui/backup`. Unit tests and demo mode get a private folder, so a test's
/// data never looks like a real backup (#371); an opted-in live write test keeps the real one.
/// Empty if there's no home folder: nothing is found there, and `write_backup` refuses it.
pub fn backup_root() -> PathBuf {
    #[cfg(test)]
    let live = LIVE_LOCK.get().is_some();
    #[cfg(not(test))]
    let live = false;
    let private = match live {
        true => None,
        false => crate::config::private_dir("backup"),
    };
    private.map_or_else(user_backup_root, |dir| dir.join("backup"))
}

fn user_backup_root() -> PathBuf {
    backup_root_in(std::env::var_os("XDG_DATA_HOME"), std::env::home_dir())
}

/// As for the settings (`config`), only absolute folders count (#600).
fn backup_root_in(xdg: Option<OsString>, home: Option<PathBuf>) -> PathBuf {
    let absolute = |p: &PathBuf| p.is_absolute();
    xdg.map(PathBuf::from)
        .filter(absolute)
        .or_else(|| Some(home.filter(absolute)?.join(".local/share")))
        .map_or_else(PathBuf::new, |data| data.join("rgbgui/backup"))
}

/// Writes backup files into `dir` and syncs them, so they outlive a power cut during the device
/// write they're made for. An error must stop that write.
pub fn write_backup<N: AsRef<Path>, B: AsRef<[u8]>>(
    dir: &Path,
    files: impl IntoIterator<Item = (N, B)>,
) -> io::Result<()> {
    if !dir.is_absolute() {
        return Err(io::Error::other(
            "no folder for backups: neither XDG_DATA_HOME nor HOME is an absolute path",
        ));
    }
    std::fs::create_dir_all(dir)?;
    // A macro can hold typed secrets; this closes the backups of older versions too. An error is
    // ignored: some file systems know no rights, and no save would work there.
    let _ = std::fs::set_permissions(backup_root(), Permissions::from_mode(0o700));
    for (name, bytes) in files {
        let path = dir.join(name);
        let mut file = File::create(&path)?;
        let written = file
            .write_all(bytes.as_ref())
            .and_then(|()| file.sync_all());
        written.inspect_err(|_| {
            // whole or not, it may not outlive a power cut, so the next try mustn't find it
            let _ = std::fs::remove_file(&path);
        })?;
    }
    // The folder, `backup` and `rgbgui`: any of them may be new. An error is ignored: some file
    // systems can't sync a folder, and no save would work there.
    for dir in dir.ancestors().take(3) {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

fn live_lock_path() -> Option<PathBuf> {
    let dir = crate::instance::runtime_dir().ok()?;
    Some(dir.join("rgbgui-live.lock"))
}

/// Whether a live write test holds the live lock: the app restores no settings then. Never
/// under `RGBGUI_MOCK` or in this crate's own tests, so another session's live test can't
/// decide them.
pub fn live_test_running() -> bool {
    !cfg!(test)
        && std::env::var_os("RGBGUI_MOCK").is_none()
        && live_lock_path().is_some_and(|p| held(&p))
}

fn held(path: &Path) -> bool {
    // no file: nothing ever locked it
    File::open(path).is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}

#[cfg(test)]
fn opted_in(env: Option<&std::ffi::OsStr>, test: &str) -> bool {
    !test.is_empty() && env.is_some_and(|v| v == test)
}

/// Creates one driver per connected device. With `RGBGUI_MOCK` set, returns only the mock devices.
pub fn detect() -> Vec<Box<dyn Device>> {
    detect_from(PROBES, std::env::var_os("RGBGUI_MOCK").is_some())
}

/// Runs the probes (only "mock" when `mock`, all others otherwise). A probe that fails or
/// panics is logged and skipped.
fn detect_from(probes: &[(&str, Probe)], mock: bool) -> Vec<Box<dyn Device>> {
    probes
        .iter()
        .filter(|(name, _)| (*name == "mock") == mock)
        .flat_map(|(name, probe)| {
            crate::worker::guarded(probe).unwrap_or_else(|e| {
                eprintln!("{name}: detection failed: {e}");
                Vec::new()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn live_write_needs_the_exact_test_name() {
        let me = "devices::x::tests::write_colour";
        assert!(opted_in(Some(OsStr::new(me)), me));
        for env in [
            None,
            Some(""),
            Some("1"),
            Some("devices::x::tests"),
            Some("devices::x::tests::write_colour2"),
        ] {
            assert!(!opted_in(env.map(OsStr::new), me), "{env:?}");
        }
        assert!(!opted_in(Some(OsStr::new("")), ""));
    }

    #[test]
    fn the_live_lock_is_seen_held_only_while_held() {
        let path = std::env::temp_dir().join(format!("rgbgui-live-{}.lock", std::process::id()));
        assert!(!held(&path), "no file");
        let file = File::create(&path).unwrap();
        assert!(!held(&path));
        file.lock().unwrap();
        assert!(held(&path));
        drop(file);
        crate::until_closed(|| !held(&path));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_test_never_backs_up_to_the_users_folder() {
        let root = backup_root();
        assert!(root.starts_with(std::env::temp_dir()), "{}", root.display());
        // the app does, where it always has
        let root = |xdg: Option<&str>, home: Option<&str>| {
            backup_root_in(xdg.map(OsString::from), home.map(PathBuf::from))
        };
        let home = Path::new("/home/u/.local/share/rgbgui/backup");
        // an empty or relative XDG_DATA_HOME doesn't count (#600)
        for xdg in [None, Some(""), Some("data"), Some("~/.local/share")] {
            assert_eq!(root(xdg, Some("/home/u")), home, "{xdg:?}");
        }
        let data = root(Some("/data"), Some("/home/u"));
        assert_eq!(data, Path::new("/data/rgbgui/backup"));
        // nowhere to go: no backup is found or made, so no device is written
        for home in [None, Some(""), Some("u")] {
            let none = root(Some("data"), home);
            assert!(std::fs::read_dir(&none).is_err());
            let e = write_backup(&none.join("dev-1"), [("a.bin", [1])]).unwrap_err();
            assert!(e.to_string().contains("no folder for backups"), "{e}");
            assert!(!Path::new("dev-1").exists());
        }
    }

    #[test]
    fn a_backup_is_written_whole_or_fails() {
        let root = backup_root().join(format!("write-backup-{}", std::process::id()));
        let dir = root.join("dev-1");
        write_backup(&dir, [("a.bin", vec![1, 2]), ("b.bin", vec![])]).unwrap();
        write_backup(&dir, [("c.bin", [3])]).unwrap();
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        assert_eq!(
            [read("a.bin"), read("b.bin"), read("c.bin")],
            [vec![1, 2], vec![], vec![3]]
        );
        assert!(write_backup(&dir.join("a.bin"), [("d.bin", [4])]).is_err());
        // a file that couldn't be written isn't left behind as a backup (#425)
        std::os::unix::fs::symlink("/dev/full", dir.join("e.bin")).unwrap();
        assert!(write_backup(&dir, [("e.bin", [5])]).is_err());
        assert!(dir.join("e.bin").symlink_metadata().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_backup_closes_the_folder_to_other_accounts() {
        let root = backup_root();
        // it changes that folder's rights: never the user's
        assert!(root.starts_with(std::env::temp_dir()), "{}", root.display());
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, Permissions::from_mode(0o755)).unwrap();
        let dir = root.join(format!("closed-{}", std::process::id()));
        write_backup(&dir, [("a.bin", [1])]).unwrap();
        let mode = std::fs::metadata(&root).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn panics() -> io::Result<Vec<Box<dyn Device>>> {
        panic!("probe exploded")
    }

    #[test]
    fn a_panicking_probe_is_skipped() {
        let probes: &[(&str, Probe)] = &[("broken", panics), ("other", mock::probe)];
        let found = detect_from(probes, false);
        assert_eq!(found.len(), mock::probe().unwrap().len());
    }
}

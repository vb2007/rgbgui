//! Saving a macro never loses one unseen (#335), against the simulated keyboard.

use super::*;

const SLOT: u8 = 3;

/// A macro that types one key `n` times over.
fn steps(usage: u32, n: usize) -> Vec<Step> {
    let key = |down| Step::Key {
        usage: 0x0007_0000 | usage,
        down,
    };
    (0..n).flat_map(|_| [key(true), key(false)]).collect()
}

fn blob(steps: &[Step]) -> Vec<u8> {
    let mut blob = encode_macro_steps(1, steps).unwrap();
    blob.resize(MACRO_BYTES, 0);
    blob
}

fn pages(blob: &[u8]) -> Vec<&'static str> {
    let hex = |p: &[u8]| p.iter().map(|b| format!("{b:02x}")).collect::<String>();
    blob.chunks(64).map(|p| &*hex(p).leak()).collect()
}

/// The replies to one `read_macro`.
fn read(blob: &[u8]) -> Vec<&'static str> {
    let p = pages(blob);
    let mut r = vec!["80010d", p[0], p[0]];
    if blob.iter().any(|b| *b != 0) {
        r.extend(["80010d", p[1], p[1], p[2], p[2], p[3], p[3]]);
    }
    r
}

/// The replies to the read-back after a write.
fn read_back(blob: &[u8]) -> Vec<&'static str> {
    let pages = pages(blob);
    pages.iter().flat_map(|p| ["80010d", p, p]).collect()
}

/// A keyboard whose page shows `shown` in the slot, answering with `replies` from then on.
fn showing(shown: &[Step], links: Vec<Vec<&'static str>>) -> Ak820Max<Fake, FakeClock> {
    let mut dev = sim_reopening(links.into_iter().map(Some).collect());
    dev.link().unwrap();
    load_everything(&mut dev);
    dev.stored.macros[usize::from(SLOT)] = Some(blob(shown));
    page(&mut dev);
    static DIRS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rgbgui-macros-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dev.backup_dir = Some(dir);
    dev
}

/// What the page gets after a command, without the reads of a refresh.
fn page(dev: &mut Ak820Max<Fake, FakeClock>) -> Option<Vec<Step>> {
    let controls = dev.assemble("1.13", &captured_state());
    match &controls.iter().find(|c| c.id == "macros").unwrap().kind {
        Kind::Macros { macros, .. } => macros[usize::from(SLOT)].steps.clone(),
        k => panic!("{k:?}"),
    }
}

fn save(dev: &mut Ak820Max<Fake, FakeClock>, steps: &[Step]) -> io::Result<()> {
    let m = Macro {
        name: "Macro 4".into(),
        repeat: Some(1),
        steps: Some(steps.to_vec()),
        bound: false,
    };
    dev.set("macros", &Value::Macro(SLOT.into(), m))
}

fn wrote(dev: &Ak820Max<Fake, FakeClock>) -> bool {
    sim_sets(dev).contains(&op::SET_MACRO)
}

#[test]
fn a_macro_changed_since_the_page_showed_it_is_not_replaced_unseen() {
    let [old, other, third, new] = [4, 5, 6, 7].map(|k| steps(k, 1));
    let mut replies = read(&blob(&other)); // another program was here
    replies.extend(read(&blob(&third))); // and again, before the second save
    replies.extend(read(&blob(&third)));
    replies.extend(read_back(&blob(&new)));
    let mut dev = showing(&old, vec![replies]);
    for now in [&other, &third] {
        let e = save(&mut dev, &new).unwrap_err().to_string();
        assert!(e.contains("macro 4 has changed on the keyboard"), "{e}");
        assert!(!wrote(&dev), "{:02x?}", sim_sets(&dev));
        assert_eq!(page(&mut dev).as_ref(), Some(now), "the page shows it");
    }
    save(&mut dev, &new).unwrap(); // the user has seen it now
    assert_eq!(page(&mut dev), Some(new));
    let saved = backups(dev.backup_dir.clone().unwrap());
    assert_eq!(saved, [("macro-04.bin".into(), blob(&third))]);
}

/// The read, and nothing else, comes between the check and the write: no other command can.
#[test]
fn the_slot_is_read_right_before_the_write() {
    let [old, new] = [4, 5].map(|k| steps(k, 1));
    let mut replies = read(&blob(&old));
    replies.extend(read_back(&blob(&new)));
    let mut dev = showing(&old, vec![replies]);
    save(&mut dev, &new).unwrap();
    backups(dev.backup_dir.clone().unwrap());
    let ops = sent(&dev.link.as_ref().unwrap().0);
    let write = ops.iter().position(|o| *o == op::SET_MACRO).unwrap();
    assert_eq!(ops[write - 6..write], [op::GET_MACRO; 6]);
}

#[test]
fn a_save_queued_over_a_replug_is_checked_too() {
    let [old, other, new] = [4, 5, 6].map(|k| steps(k, 1));
    for (now, taken) in [(&old, true), (&other, false)] {
        let mut replies = read(&blob(now));
        replies.extend(read_back(&blob(&new)));
        let mut dev = showing(&old, vec![vec![], replies]);
        let dir = dev.backup_dir.clone().unwrap();
        dev.drop_link();
        dev.link().unwrap();
        dev.backup_dir = Some(dir.clone()); // not the user's folder
        assert_eq!(save(&mut dev, &new).is_ok(), taken);
        assert_eq!(wrote(&dev), taken);
        backups(dir);
    }
    // the page has nothing to show for the slot since the replug
    let mut dev = showing(&old, vec![vec![], read(&blob(&old))]);
    let dir = dev.backup_dir.clone().unwrap();
    dev.drop_link();
    dev.link().unwrap();
    assert_eq!(page(&mut dev), None);
    let e = save(&mut dev, &new).unwrap_err().to_string();
    assert!(e.contains("macro 4 wasn't loaded yet"), "{e}");
    assert!(!wrote(&dev));
    assert_eq!(page(&mut dev), Some(old));
    backups(dir);
}

#[test]
fn each_replaced_macro_gets_a_backup_of_its_own() {
    let [a, b, c] = [4, 5, 6].map(|k| steps(k, 1));
    let mut replies = Vec::new();
    // a -> b, b -> c, c -> a: each saves what it replaces
    for (now, new) in [(&a, &b), (&b, &c), (&c, &a)] {
        replies.extend(read(&blob(now)));
        replies.extend(read_back(&blob(new)));
    }
    // another program puts c back, which the newest backup holds
    replies.extend(read(&blob(&c)));
    replies.extend(read(&blob(&c)));
    replies.extend(read_back(&blob(&b)));
    let mut dev = showing(&a, vec![replies]);
    for new in [&b, &c, &a] {
        save(&mut dev, new).unwrap();
        page(&mut dev);
    }
    save(&mut dev, &b).unwrap_err();
    page(&mut dev);
    save(&mut dev, &b).unwrap();
    let saved = backups(dev.backup_dir.clone().unwrap());
    let want = [
        ("macro-04.bin", &a),
        ("macro-04-2.bin", &b),
        ("macro-04-3.bin", &c),
    ]
    .map(|(name, steps)| (name.to_string(), blob(steps)));
    assert_eq!(saved, want);
}

#[test]
fn without_a_backup_nothing_is_written() {
    let [old, new] = [4, 5].map(|k| steps(k, 1));
    let mut dev = showing(&old, vec![read(&blob(&old))]);
    let dir = dev.backup_dir.clone().unwrap();
    std::fs::write(dir.join("file"), b"").unwrap();
    let no_folder = dir.join("file/inside");
    dev.backup_dir = Some(no_folder.clone());
    let e = save(&mut dev, &new).unwrap_err().to_string();
    assert!(e.contains(no_folder.to_str().unwrap()), "{e}");
    assert!(!wrote(&dev));
    backups(dir);
}

/// #429: a folder deleted since the last backup is made again.
#[test]
fn a_deleted_backup_folder_is_made_again() {
    let [old, new] = [4, 5].map(|k| steps(k, 1));
    let mut replies = read(&blob(&old));
    replies.extend(read_back(&blob(&new)));
    let mut dev = showing(&old, vec![replies]);
    let dir = dev.backup_dir.clone().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    save(&mut dev, &new).unwrap();
    assert_eq!(backups(dir), [("macro-04.bin".into(), blob(&old))]);
}

/// A slot that already holds the macro (a failed read-back, say) isn't written again.
#[test]
fn an_equal_slot_needs_no_second_save() {
    let new = steps(5, 1);
    let mut dev = showing(&steps(4, 1), vec![read(&blob(&new)).repeat(2)]);
    save(&mut dev, &new).unwrap();
    dev.shown_macros[usize::from(SLOT)] = None;
    save(&mut dev, &new).unwrap();
    assert!(!wrote(&dev), "written again");
    assert!(backups(dev.backup_dir.clone().unwrap()).is_empty());
}

/// #1063: a macro that reads empty all at once may be another program's answer, so it's no
/// "nothing to lose": what the page showed is saved before the next save can replace it (#1083).
#[test]
fn a_macro_that_reads_empty_all_at_once_is_not_replaced_unseen() {
    let new = steps(5, 1);
    let mut left_over = blob(&[]);
    left_over[100] = 7; // past the end marker, from a longer macro
    let mut replies = read(&left_over).repeat(4); // twice for each save
    replies.extend(read_back(&blob(&new)));
    let mut dev = showing(&steps(4, 1), vec![replies]);
    let e = save(&mut dev, &new).unwrap_err().to_string();
    assert!(e.contains("macro 4 has changed on the keyboard"), "{e}");
    assert!(!wrote(&dev));
    assert_eq!(page(&mut dev), Some(vec![]), "the page shows it");
    save(&mut dev, &new).unwrap();
    assert!(wrote(&dev));
    let saved = backups(dev.backup_dir.clone().unwrap());
    assert_eq!(saved, [("macro-04.bin".into(), blob(&steps(4, 1)))]);
}

/// #1098: another program stored a macro in a slot the page shows as empty, and the first answer
/// is another one's, about an empty slot.
#[test]
fn a_slot_that_reads_empty_is_read_again() {
    let [other, new] = [4, 5].map(|k| steps(k, 1));
    let mut replies = read(&blob(&[]));
    replies.extend(read(&blob(&other)));
    let mut dev = showing(&[], vec![replies]);
    let e = save(&mut dev, &new).unwrap_err().to_string();
    assert!(e.contains("macro 4 has changed on the keyboard"), "{e}");
    assert!(!wrote(&dev));
    assert_eq!(page(&mut dev), Some(other), "the page shows it");
    backups(dev.backup_dir.clone().unwrap());
    // the second reading fails: the macro shown stays
    let old = steps(6, 1);
    let mut dev = showing(&old, vec![read(&blob(&[]))]);
    save(&mut dev, &new).unwrap_err();
    assert_eq!(page(&mut dev), Some(old), "still shown");
    assert!(!wrote(&dev));
    backups(dev.backup_dir.clone().unwrap());
}

/// #1083: with no backup of it, the macro shown stays loaded, so the next save is refused too.
#[test]
fn a_macro_shown_is_not_forgotten_without_a_backup() {
    let [old, new] = [4, 5].map(|k| steps(k, 1));
    let mut dev = showing(&old, vec![read(&blob(&[])).repeat(4)]);
    let dir = dev.backup_dir.clone().unwrap();
    std::fs::write(dir.join("file"), b"").unwrap();
    dev.backup_dir = Some(dir.join("file/inside"));
    for _ in 0..2 {
        let e = save(&mut dev, &new).unwrap_err().to_string();
        assert!(e.contains("file/inside"), "{e}");
        assert!(!wrote(&dev));
        assert_eq!(page(&mut dev).as_ref(), Some(&old), "still shown");
    }
    backups(dir);
}

/// #1063: the same in a restore, which goes on: what was loaded is saved before it's replaced.
#[test]
fn a_restore_saves_the_loaded_macro_when_the_slot_reads_empty() {
    let [old, new] = [4, 5].map(|k| steps(k, 1));
    let mut replies = read(&blob(&[]));
    replies.extend(read_back(&blob(&new)));
    let mut dev = showing(&old, vec![replies]);
    dev.restore_write(RestoreWrite::Macro(SLOT, 1, new))
        .unwrap();
    let saved = backups(dev.backup_dir.clone().unwrap());
    assert_eq!(saved, [("macro-04.bin".into(), blob(&old))]);
}

//! "Apply key colours" never replaces a picture unseen, and unsaved colours don't hold the
//! Picture choice (#364), against the simulated keyboard.

use super::*;

const RED: Rgb = [255, 0, 0];

/// A keyboard whose page shows picture 1 with `stored` on every key, key 5 then set to red.
fn showing(stored: Rgb) -> Ak820Max<Fake, FakeClock> {
    let mut dev = sim_picture();
    dev.detected = true;
    refresh(&mut dev, PICTURE_1, stored, PICTURE_1);
    dev.set("keys", &Value::LedColor(5, RED)).unwrap();
    dev
}

fn with_red(stored: Rgb) -> [Rgb; 128] {
    let mut colors = [stored; 128];
    colors[5] = RED;
    colors
}

/// "Apply key colours" on a board that has `stored` by now, past the upload's cooldown.
fn apply(dev: &mut Ak820Max<Fake, FakeClock>, stored: Rgb) -> io::Result<()> {
    dev.clock.sleep(UPLOAD_INTERVAL);
    apply_answers(dev, stored, PICTURE_1);
    dev.set("keys_apply", &Value::Trigger)
}

/// The picture pages sent on this link.
fn uploaded(dev: &Ak820Max<Fake, FakeClock>) -> Vec<Report> {
    let frames = &dev.link.as_ref().unwrap().0.transport.frames;
    let pages = frames.iter().filter(|f| f[0] == op::SET_USERPIC);
    pages.copied().collect()
}

#[test]
fn a_picture_changed_since_the_page_showed_it_is_not_replaced_unseen() {
    let mut dev = showing([1; 3]);
    // another program was here, and again before the second try
    for now in [[7; 3], [8; 3]] {
        let e = apply(&mut dev, now).unwrap_err().to_string();
        assert!(e.contains("Picture 1 has changed on the keyboard"), "{e}");
        assert!(uploaded(&dev).is_empty());
        assert_eq!(dev.host.picture, with_red(now).map(Some), "the page has it");
        assert_eq!(dev.host.edits[&0].iter().flatten().count(), 1);
    }
    apply(&mut dev, [8; 3]).unwrap(); // the user has seen it now
    assert_eq!(uploaded(&dev), encode_userpic(&with_red([8; 3])));
    assert!(!dev.host.unsaved());
    let saved = backups(dev.backup_dir.take().unwrap());
    assert_eq!(saved, [("picture-1.bin".into(), [8; 3 * 128].to_vec())]);
}

#[test]
fn an_apply_queued_over_a_replug_is_checked_too() {
    for (now, taken) in [([1; 3], true), ([7; 3], false)] {
        let mut dev = showing([1; 3]);
        dev.drop_link();
        let mut replies: Vec<Report> = IDENTIFY.iter().map(|r| hex(r)).collect();
        replies.push(hex(PICTURE_1));
        replies.extend(stored_picture(now));
        if !taken {
            replies.extend(stored_picture(now)); // not what the page showed: read again
        }
        replies.extend([hex(PICTURE_1), hex(PICTURE_1)]);
        let mut fake = Some(Fake {
            replies,
            log: vec![],
            frames: vec![],
            board_led: None,
            now: dev.clock.0.clone(),
        });
        dev.open = Box::new(move || Ok(fake.take().unwrap()));
        dev.link().unwrap();
        let dir =
            std::env::temp_dir().join(format!("rgbgui-replug-{}-{taken}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dev.backup_dir = Some(dir.clone()); // not the user's folder
        assert_eq!(dev.set("keys_apply", &Value::Trigger).is_ok(), taken);
        assert_eq!(uploaded(&dev).is_empty(), !taken);
        backups(dir);
    }
}

/// Each picture an upload replaces is backed up, the app's own too.
#[test]
fn each_replaced_picture_gets_a_backup_of_its_own() {
    let mut dev = showing([1; 3]);
    apply(&mut dev, [1; 3]).unwrap();
    // the board has what was uploaded: another change isn't refused
    dev.set("keys", &Value::LedColor(5, [1; 3])).unwrap();
    dev.clock.sleep(UPLOAD_INTERVAL);
    let bytes = with_red([1; 3]).concat();
    let mut replies = vec![hex(PICTURE_1)];
    for page in bytes.chunks(REPORT_LEN) {
        let page = hex(&page.iter().map(|b| format!("{b:02x}")).collect::<String>());
        replies.extend([hex("80010d"), page, page]);
    }
    replies.extend([hex(PICTURE_1); 2]);
    dev.link.as_mut().unwrap().0.transport.replies = replies;
    dev.set("keys_apply", &Value::Trigger).unwrap();
    let saved = backups(dev.backup_dir.take().unwrap());
    let want = [
        ("picture-1.bin".into(), [1; 3 * 128].to_vec()),
        ("picture-1-2.bin".into(), bytes),
    ];
    assert_eq!(saved, want);
}

#[test]
fn without_a_backup_nothing_is_uploaded() {
    let mut dev = showing([1; 3]);
    apply_answers(&mut dev, [1; 3], PICTURE_1);
    let dir = dev.backup_dir.clone().unwrap();
    backups(dir.clone());
    std::fs::write(&dir, b"").unwrap(); // a file where the folder should be
    assert!(dev.set("keys_apply", &Value::Trigger).is_err());
    assert!(uploaded(&dev).is_empty() && dev.host.unsaved());
    std::fs::remove_file(dir).unwrap();
}

/// The page had no colours for the picture (it's only read in the Per-key effect): the keys the
/// user didn't set keep the board's, and what's replaced is backed up.
#[test]
fn a_picture_never_shown_keeps_the_keys_not_set() {
    let mut dev = sim_picture();
    dev.host.picture = vec![None; 128];
    dev.set("keys", &Value::LedColor(5, RED)).unwrap();
    apply(&mut dev, [7; 3]).unwrap();
    assert_eq!(uploaded(&dev), encode_userpic(&with_red([7; 3])));
    let saved = backups(dev.backup_dir.take().unwrap());
    assert_eq!(saved, [("picture-1.bin".into(), [7; 3 * 128].to_vec())]);
}

/// After an upload that broke off, the board may hold a part of it: trying again isn't refused.
#[test]
fn an_upload_that_broke_off_can_be_repeated() {
    let mut dev = showing([1; 3]);
    apply_answers(&mut dev, [1; 3], PICTURE_2); // another picture once the pages are out
    dev.set("keys_apply", &Value::Trigger).unwrap_err();
    dev.link.as_mut().unwrap().0.transport.frames.clear();
    apply(&mut dev, [9; 3]).unwrap();
    assert_eq!(uploaded(&dev), encode_userpic(&with_red([1; 3])));
    backups(dev.backup_dir.take().unwrap());
}

#[test]
fn nothing_is_uploaded_if_the_board_has_the_colours_already() {
    let mut dev = showing([1; 3]);
    dev.host.edits.clear();
    dev.set("keys", &Value::LedColor(5, [7; 3])).unwrap();
    apply(&mut dev, [7; 3]).unwrap();
    assert!(uploaded(&dev).is_empty() && !dev.host.unsaved());
    assert!(backups(dev.backup_dir.take().unwrap()).is_empty());
}

#[test]
fn another_picture_can_be_chosen_with_unsaved_key_colours() {
    let mut dev = showing([1; 3]);
    let c = refresh(&mut dev, PICTURE_1, [1; 3], PICTURE_1);
    let choice = c.iter().find(|c| c.id == "direction@13").unwrap();
    assert!(dev.host.unsaved() && choice.enabled);
    answers(&mut dev, &[PICTURE_1]);
    dev.set("direction@13", &Value::Index(1)).unwrap();
    let frames = &dev.link.as_ref().unwrap().0.transport.frames;
    let write = frames.iter().find(|f| f[0] == op::SET_LEDPARAM).unwrap();
    assert_eq!(write[4] >> 4, 1, "picture 2");
    refresh(&mut dev, PICTURE_2, [9; 3], PICTURE_2);
    assert_eq!(dev.host.picture, vec![Some([9; 3]); 128]);
    // and back: the colours are there to apply
    refresh(&mut dev, PICTURE_1, [1; 3], PICTURE_1);
    assert_eq!(dev.host.picture, with_red([1; 3]).map(Some));
}

/// Picture 2 was chosen but couldn't be read for the page: it isn't compared with picture 1.
#[test]
fn a_picture_is_never_compared_with_another_ones_colours() {
    let mut dev = showing([1; 3]);
    refresh(&mut dev, PICTURE_2, [9; 3], PICTURE_1); // changed during the read: dropped
    dev.set("keys@2", &Value::LedColor(5, RED)).unwrap();
    dev.clock.sleep(UPLOAD_INTERVAL);
    apply_answers(&mut dev, [9; 3], PICTURE_2);
    let replies = &mut dev.link.as_mut().unwrap().0.transport.replies;
    let shown = replies.len() - 2;
    (replies[0], replies[shown]) = (hex(PICTURE_2), hex(PICTURE_2));
    dev.set("keys_apply@2", &Value::Trigger).unwrap();
    assert_eq!(uploaded(&dev), encode_userpic(&with_red([9; 3])));
    let saved = backups(dev.backup_dir.take().unwrap());
    assert_eq!(saved, [("picture-2.bin".into(), [9; 3 * 128].to_vec())]);
}

/// A restore's picture is the one the page shows from then on: the next Apply isn't refused.
#[test]
fn a_restored_picture_counts_as_shown() {
    let mut dev = showing([1; 3]);
    let mut replies = stored_picture([1; 3]).repeat(2); // it differs: read again
    replies.extend([hex(PICTURE_1); 2]); // before the first page and after the last
    dev.link.as_mut().unwrap().0.transport.replies = replies;
    let restored = RestoreWrite::Picture(0, Box::new([[7; 3]; 128]));
    assert!(dev.restore_write(restored).unwrap());
    dev.set("keys", &Value::LedColor(5, RED)).unwrap();
    apply(&mut dev, [7; 3]).unwrap();
    assert_eq!(uploaded(&dev)[7..], encode_userpic(&with_red([7; 3])));
    backups(dev.backup_dir.take().unwrap());
}

/// #944: the way back after a wrong "Fill all".
#[test]
fn discard_shows_the_keyboards_colours_again_and_sends_nothing() {
    let mut dev = showing([1; 3]);
    dev.host.edits.insert(1, vec![Some(RED); 128]); // unsaved in picture 2
    let on = |c: Vec<Control>| c.iter().find(|c| c.id == "keys_discard").unwrap().enabled;
    assert!(on(refresh(&mut dev, PICTURE_1, [1; 3], PICTURE_1)));
    let log = |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
    let before = log(&dev);
    dev.set("keys_discard", &Value::Trigger).unwrap();
    assert!(!on(dev.controls().unwrap()));
    assert_eq!(log(&dev), before, "not even a read");
    assert_eq!(dev.host.picture, vec![Some([1; 3]); 128]);
    assert_eq!(dev.host.edits.keys().collect::<Vec<_>>(), [&1]);
    // a press for a picture that isn't shown any more leaves the shown one alone
    dev.set("keys", &Value::LedColor(5, RED)).unwrap();
    dev.set("keys_discard@2", &Value::Trigger).unwrap();
    assert_eq!(dev.host.picture, with_red([1; 3]).map(Some));
    assert_eq!(dev.host.edits.keys().collect::<Vec<_>>(), [&0]);
}

/// After an upload that broke off, the page doesn't know what the keyboard has: it's read again.
#[test]
fn discard_reads_colours_it_does_not_know() {
    let mut dev = showing([1; 3]);
    apply_answers(&mut dev, [1; 3], PICTURE_2);
    dev.set("keys_apply", &Value::Trigger).unwrap_err();
    dev.set("keys_discard", &Value::Trigger).unwrap();
    assert_eq!(dev.host.picture, vec![None; 128]);
    refresh(&mut dev, PICTURE_1, [9; 3], PICTURE_1);
    assert_eq!(dev.host.picture, vec![Some([9; 3]); 128]);
    assert!(!dev.host.unsaved());
    backups(dev.backup_dir.take().unwrap());
}

/// #1083: a picture that isn't the one shown may be another program's answer. One that reads
/// differently the second time fills no keys and replaces nothing.
#[test]
fn a_picture_that_reads_differently_twice_is_not_replaced() {
    for shown in [None, Some(vec![[1; 3]; 128])] {
        let mut dev = sim_picture();
        dev.host.picture = vec![None; 128];
        dev.host.picture_stored = shown.clone();
        dev.set("keys", &Value::LedColor(5, RED)).unwrap();
        let page = dev.host.picture.clone();
        dev.clock.sleep(UPLOAD_INTERVAL);
        apply_answers(&mut dev, [0; 3], PICTURE_1);
        let replies = &mut dev.link.as_mut().unwrap().0.transport.replies;
        let one = stored_picture([0; 3]).len();
        replies.splice(1 + one..1 + 2 * one, stored_picture([7; 3]));
        let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("Picture 1 read differently"), "{e}");
        assert!(uploaded(&dev).is_empty());
        assert_eq!(
            (&dev.host.picture, &dev.host.picture_stored),
            (&page, &shown)
        );
        assert!(
            dev.host.unsaved() && !dev.picture_read,
            "read by the next refresh"
        );
        assert!(backups(dev.backup_dir.take().unwrap()).is_empty());
    }
}

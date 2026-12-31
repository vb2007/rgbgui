//! AJAZZ AK820 MAX (AJAZZ × NACODEX, magnetic switches, screen), ROYUAN yc500 firmware on
//! USB 3151:4015, board id 1694.
//!
//! The protocol is 64-byte feature reports, report ID 0, on the vendor interface (usage page
//! 0xFFFF, usage 2, USB interface 2). See the research dossier on issue #11.
//! All traffic goes through `Link`: an opcode allowlist with payload checks, and pacing (2 s of
//! silence after every SET) after a SET stalled the endpoint once. Every write class here was
//! verified on the board; per-key Hall values are write-only on firmware 1.13.

pub const VID: u16 = 0x3151;
pub const PID: u16 = 0x4015;
/// Reply to identify (0x8F) that names this board; 3151:4015 alone is shared by 90+ boards.
pub const DEVICE_ID: u32 = 1694;
pub const REPORT_LEN: usize = 64;

pub type Report = [u8; REPORT_LEN];

pub mod op {
    pub const SET_PROFILE: u8 = 0x05;
    pub const SET_KBOPTION: u8 = 0x06;
    pub const SET_DEBOUNCE: u8 = 0x11;
    pub const SET_SLEEP: u8 = 0x12;
    pub const SET_CLOCK: u8 = 0x28;
    /// Factory reset (PROTOCOL.md §5.2): on no list, only `Link::factory_reset` sends it.
    pub const FACTORY_RESET: u8 = 0x02;
    /// Screen picture announce and data: on no allowlist; only `Link::upload_screen` (after
    /// `screen_upload_ok`) and `Link::send_animation` (after `Animation::whole`) send them.
    pub const SCREEN_START: u8 = 0xA5;
    pub const SCREEN_DATA: u8 = 0x25;

    pub const SET_LEDPARAM: u8 = 0x07;
    pub const SET_USERPIC: u8 = 0x0C;
    pub const SET_KEY_SLOT: u8 = 0x13;
    pub const SET_FN_SLOT: u8 = 0x15;

    pub const SET_MACRO: u8 = 0x16;
    pub const SET_HALL_KEY: u8 = 0x1A;
    pub const SET_HALL_PRESET: u8 = 0x1D;
    pub const GET_MACRO: u8 = 0x8B;
    pub const GET_USERPIC: u8 = 0x8C;
    pub const GET_REV: u8 = 0x80;
    pub const GET_PROFILE: u8 = 0x85;
    pub const GET_KBOPTION: u8 = 0x86;
    pub const GET_LEDPARAM: u8 = 0x87;
    pub const GET_KEYMATRIX: u8 = 0x89;
    pub const GET_FN: u8 = 0x90;
    pub const GET_DEBOUNCE: u8 = 0x91;
    pub const GET_SLEEP: u8 = 0x92;
    pub const GET_AUTO_OS: u8 = 0x97;
    pub const GET_HALL_PRESET: u8 = 0x9D;
    pub const GET_REPORT_RATE: u8 = 0x84;
    pub const IDENTIFY: u8 = 0x8F;
}

fn ck(bytes: &[u8]) -> u8 {
    0xFF - bytes.iter().fold(0u8, |s, b| s.wrapping_add(*b))
}

/// Command with params at 1.., checksum over bytes 0..=6 at byte 7 ("Bit7").
pub fn packet(opcode: u8, params: &[u8]) -> Report {
    assert!(params.len() <= 6, "Bit7 packets carry at most 6 params");
    let mut r = [0u8; REPORT_LEN];
    r[0] = opcode;
    r[1..1 + params.len()].copy_from_slice(params);
    r[7] = ck(&r[..7]);
    r
}

/// Firmware replies echo the opcode; an unsupported opcode returns the previous reply instead.
pub fn check_echo(reply: &Report, opcode: u8) -> Option<&Report> {
    (reply[0] == opcode).then_some(reply)
}

pub fn decode_identify(reply: &Report) -> Option<u32> {
    check_echo(reply, op::IDENTIFY).map(|r| u32::from_le_bytes([r[1], r[2], r[3], r[4]]))
}

/// Firmware revision as BCD digits, e.g. reply `80 13 01` is "1.13".
pub fn decode_revision(reply: &Report) -> Option<String> {
    check_echo(reply, op::GET_REV).map(|r| format!("{:x}.{:02x}", r[2], r[1]))
}

/// Backlight state. `speed` is the wire value (4 − the shown speed on this board).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedParam {
    pub mode: u8,
    pub speed: u8,
    pub brightness: u8,
    /// High nibble: direction/pattern option. Low nibble: 7/8 fixed colour vs rainbow (order is
    /// per board), 0..=6 a preset colour index.
    pub flags: u8,
    pub rgb: [u8; 3],
}

/// Highest wire mode we ever send; some yc500 images have no range guard.
pub const MAX_MODE: u8 = 19;

/// `None` for a field the board does not take, so a restore never sends something else.
pub fn encode_ledparam(p: &LedParam) -> Option<Report> {
    // speed up to 5 covers every scale reported for this family, so the board's own value
    // passes through; the speed control sends wire 0..=4
    if p.mode > MAX_MODE || p.speed > 5 || p.brightness > 4 {
        return None;
    }
    let mut r = [0u8; REPORT_LEN];
    r[..8].copy_from_slice(&[
        op::SET_LEDPARAM,
        p.mode,
        p.speed,
        p.brightness,
        p.flags,
        p.rgb[0],
        p.rgb[1],
        p.rgb[2],
    ]);
    r[8] = ck(&r[..8]); // LEDPARAM is "Bit8": checksum over 0..=7 at byte 8
    Some(r)
}

pub fn decode_ledparam(reply: &Report) -> Option<LedParam> {
    check_echo(reply, op::GET_LEDPARAM).map(|r| LedParam {
        mode: r[1],
        speed: r[2],
        brightness: r[3],
        flags: r[4],
        rgb: [r[5], r[6], r[7]],
    })
}

/// 128 slots × 4 bytes, read as 8 raw pages: `packet(op::GET_KEYMATRIX, &[layer, page])`,
/// or `op::GET_FN` with `[0, page]`.
pub const KEYMAP_PAGES: u8 = 8;
pub type Keymap = [[u8; 4]; 128];

pub fn decode_keymap(pages: &[Report]) -> Option<Keymap> {
    if pages.len() != KEYMAP_PAGES as usize {
        return None;
    }
    let mut map = [[0u8; 4]; 128];
    for (i, slot) in pages
        .iter()
        .flatten()
        .collect::<Vec<_>>()
        .chunks(4)
        .enumerate()
    {
        map[i] = [*slot[0], *slot[1], *slot[2], *slot[3]];
    }
    Some(map)
}

/// A DKS row byte per action, as the grid's 16 cells (row-major, 0..=3 each), and back.
pub fn dks_cells(maps: [u8; 4]) -> Vec<u8> {
    maps.iter()
        .flat_map(|m| (0..4).map(move |s| (m >> (2 * s)) & 3))
        .collect()
}

/// A DKS row (one action's four stages, 0..=3 each) the board can end. 2 holds the key from
/// its stage to the next one; 3 is still holding at the next stage, so a 2 or 3 must follow it.
/// No hold starts at the last stage ("release past start"): nothing would release it. The
/// vendor app and sharkfin never write either.
fn dks_row_ok(row: &[u8]) -> bool {
    row[3] <= 1 && (0..3).all(|s| row[s] != 3 || row[s + 1] >= 2)
}

/// Why `dks_maps` refused a grid of the right size, in the grid's own words.
pub const HOLD_MUST_END: &str = "a hold must end: put Hold to next or Keep holding after a \
     Keep holding, and only None or Tap at Release past start";

/// `None` for a malformed grid, or one with a row the board can't end (`dks_row_ok`).
pub fn dks_maps(cells: &[u8]) -> Option<[u8; 4]> {
    if cells.len() != 16 || cells.iter().any(|c| *c > 3) || !cells.chunks(4).all(dks_row_ok) {
        return None;
    }
    let mut maps = [0; 4];
    for (row, map) in maps.iter_mut().enumerate() {
        *map = (0..4).fold(0, |m, s| m | cells[row * 4 + s] << (2 * s));
    }
    Some(maps)
}

/// `13 layer slot` for an auxiliary layer (#137): layer 1 (the mod-tap tap, DKS action 2) and
/// layers 2 and 3 (DKS actions 3 and 4).
pub fn encode_binding(layer: u8, slot: u8, action: [u8; 4]) -> Option<Report> {
    let mut r = packet(op::SET_KEY_SLOT, &[layer, slot]);
    r[8..12].copy_from_slice(&action);
    binding_ok(&r).then_some(r)
}

/// The only auxiliary keymap writes: layers 1..3 (UI layer 1's mod-tap taps and DKS actions),
/// a real key that is neither Esc, Fn nor the knob, nothing outside the action. Layers 5..7
/// (UI layer 2) are left out: a layer-4 switch record works (2026-12-30, #285), but no key mode
/// and no row of 5..7 was ever tried there (#137).
fn binding_ok(r: &Report) -> bool {
    r[0] == op::SET_KEY_SLOT
        && (1..=3).contains(&r[1])
        && KEYS.iter().any(|k| k.led_index == r[2])
        && ![0, 65, 53, 90, 91].contains(&r[2])
        && r[3..7] == [0; 4]
        && !fn_action(r[8..12].try_into().expect("4 bytes"))
        && r[12..].iter().all(|b| *b == 0)
}

/// The DKS bytes of a 0x1A record: in DKS mode a start point of 3..=23 and only rows the
/// board can end (`dks_row_ok`); in any other mode, all zero.
fn dks_bytes_ok(r: &Report) -> bool {
    if r[3] == DKS {
        (3..=23).contains(&r[11])
            && r[12..16]
                .iter()
                .all(|m| dks_row_ok(&dks_cells([*m, 0, 0, 0])))
    } else {
        r[11..16] == [0; 5]
    }
}

/// Fn or Right Fn (`0A 01 xx xx`): this app never toggles or mod-taps it, puts it in DKS or
/// binds it in an auxiliary layer, as far as it can know the key's mode (see `KEY_MODES`); our
/// safety rule (#137), since a latched Fn turns later presses into Fn combos.
fn fn_action(code: [u8; 4]) -> bool {
    code[..2] == [0x0A, 0x01]
}

/// One keymap slot: `13 layer slot … CK` with the 4-byte action at bytes 8..12. Flash write.
pub fn encode_key_slot(layer: u8, slot: u8, action: [u8; 4]) -> Option<Report> {
    if layer > 7 || slot > 127 {
        return None;
    }
    let mut r = packet(op::SET_KEY_SLOT, &[layer, slot]);
    r[8..12].copy_from_slice(&action);
    Some(r)
}

/// Macro slots: 50, each a 256-byte blob read as 4 raw pages with `op::GET_MACRO [slot, page]`.
pub const MACRO_SLOTS: u8 = 50;
pub const MACRO_BYTES: usize = 256;

/// A macro blob as `16 slot page 38 last … CK` pages with 56 bytes from byte 8, from page 0
/// up to the last page holding data (at least one, so an all-zero blob clears the slot).
pub fn encode_macro(slot: u8, blob: &[u8]) -> Option<Vec<Report>> {
    if slot >= MACRO_SLOTS || blob.len() > MACRO_BYTES {
        return None;
    }
    // every page the encoding covers, the end marker included: pages that aren't sent keep
    // their old bytes on the board (seen live, #67)
    let used = blob.len().div_ceil(56).max(1);
    Some(
        (0..used)
            .map(|page| {
                let last = u8::from(page + 1 == used);
                let mut r = packet(op::SET_MACRO, &[slot, page as u8, 56, last]);
                let data = blob
                    .get(page * 56..blob.len().min(page * 56 + 56))
                    .unwrap_or(&[]);
                r[8..8 + data.len()].copy_from_slice(data);
                r
            })
            .collect(),
    )
}

/// One key's Hall-effect settings as raw wire values (write-only on firmware 1.13).
/// Actuation and release: tenths of a mm − 1 (0..=39). Rapid-trigger steps: tenths (2..=25).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HallKey {
    /// Low 7 bits: 0 normal, 2 DKS, 3 mod-tap, 4/5 toggle; bit 7 rapid trigger.
    pub mode: u8,
    pub actuation: u8,
    pub release: u8,
    pub rt_press: u8,
    pub rt_release: u8,
    /// Mod-tap hold time in 10 ms units.
    pub mod_tap: u8,
    /// Bottom dead zone, tenths of a mm − 1; never 0.
    pub dead_zone: u8,
    /// DKS start point, tenths of a mm − 2 (3..=23), sent in DKS mode only.
    /// shortcut: the vendor writes tenths − 2 but reads it back raw (PROTOCOL.md open item 6);
    /// this follows the write until a live check settles it. Only the default (5) was tried.
    pub dks_start: u8,
    /// DKS trigger maps, one byte per action row: stages s0 | s1<<2 | s2<<4 | s3<<6.
    pub dks_maps: [u8; 4],
}

/// The firmware defaults for a key with no saved settings (the vendor app's fill values).
pub const HALL_DEFAULT: HallKey = HallKey {
    mode: 0,
    actuation: 18,
    release: 28,
    rt_press: 2,
    rt_release: 2,
    mod_tap: 20,
    dead_zone: 36,
    dks_start: 5, // 0.7 mm, the vendor's default
    dks_maps: [0; 4],
};

/// `1A layer 01 mode actuation 00 slot CK release rt rt …`, dead zone at byte 25.
pub fn encode_hall_key(layer: u8, slot: u8, k: &HallKey) -> Option<Report> {
    let ok = layer <= 7
        && slot <= 127
        && k.actuation <= 39
        && k.release <= 39
        && (2..=25).contains(&k.rt_press)
        && (2..=25).contains(&k.rt_release)
        && (1..=39).contains(&k.dead_zone);
    if !ok {
        return None;
    }
    let mut r = packet(op::SET_HALL_KEY, &[layer, 1, k.mode, k.actuation, 0, slot]);
    r[8] = k.release;
    r[9] = k.rt_press;
    r[10] = k.rt_release;
    r[16] = k.mod_tap;
    r[25] = k.dead_zone;
    if k.mode == DKS {
        r[11] = k.dks_start;
        r[12..16].copy_from_slice(&k.dks_maps);
    }
    payload_ok(&r).then_some(r)
}

/// `11 00 value`: debounce ("key sensitivity" in the vendor app), 1 fast ..= 10 slow.
pub fn encode_debounce(value: u8) -> Option<Report> {
    (1..=10)
        .contains(&value)
        .then(|| packet(op::SET_DEBOUNCE, &[0, value]))
}

/// `12 …` with four u16 LE seconds at bytes 8..16: light sleep BT, light sleep 2.4G, deep
/// sleep BT, deep sleep 2.4G. Read back with 0x92 at bytes 1..9 (other offsets).
pub fn encode_sleep(secs: [u16; 4]) -> Option<Report> {
    let mut r = packet(op::SET_SLEEP, &[]);
    for (i, s) in secs.iter().enumerate() {
        r[8 + 2 * i..10 + 2 * i].copy_from_slice(&s.to_le_bytes());
    }
    payload_ok(&r).then_some(r)
}

/// The four sleep times from a 0x92 reply (bytes 1..9, u16 LE).
fn decode_sleep(r: &Report) -> [u16; 4] {
    [0, 1, 2, 3].map(|i| u16::from_le_bytes([r[1 + 2 * i], r[2 + 2 * i]]))
}

/// `28 … YH YL MO DD HH MI SS` at bytes 8..15: the screen clock, year big-endian, local time.
/// The board can't be asked the time, so this is write-only.
pub fn encode_clock(year: u16, [month, day, hour, minute, second]: [u8; 5]) -> Option<Report> {
    let mut r = packet(op::SET_CLOCK, &[]);
    r[8..10].copy_from_slice(&year.to_be_bytes());
    let second = if second == 60 { 59 } else { second }; // a leap second; 255 stays refused
    r[10..15].copy_from_slice(&[month, day, hour, minute, second]);
    payload_ok(&r).then_some(r)
}

/// The local wall-clock time, as the screen clock wants it.
fn local_time() -> io::Result<(u16, [u8; 5])> {
    // SAFETY: time(NULL) only returns
    local_time_at(unsafe { libc::time(std::ptr::null_mut()) })
}

/// `local_time` at `secs` since 1970.
fn local_time_at(secs: libc::time_t) -> io::Result<(u16, [u8; 5])> {
    unsafe extern "C" {
        fn tzset(); // the libc crate has it for Windows only
    }
    // SAFETY: tzset takes nothing and has a lock of its own; localtime_r writes into the zeroed
    // tm we own
    let tm = unsafe {
        // localtime_r alone keeps the time zone of its first call
        tzset();
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return Err(io::Error::other("local time unavailable"));
        }
        tm
    };
    // out-of-range values become 0 or 255, which `encode_clock` refuses
    let year = u16::try_from(tm.tm_year + 1900).unwrap_or(0);
    let rest = [tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec];
    Ok((year, rest.map(|v| u8::try_from(v).unwrap_or(u8::MAX))))
}

/// `05 layer`: the active key layer, 0 (UI layer 1) or 4 (UI layer 2).
pub fn encode_layer(profile: u8) -> Option<Report> {
    (profile == 0 || profile == 4).then(|| packet(op::SET_PROFILE, &[profile]))
}

/// The light-sleep controls: (id, label, index into `State::sleep`, allowed minutes), the
/// vendor app's 1..=60 min.
const SLEEP: [(&str, &str, usize, (u16, u16)); 2] = [
    ("sleep_bt", "Light sleep (Bluetooth)", 0, (1, 60)),
    ("sleep_rf", "Light sleep (2.4\u{a0}GHz)", 1, (1, 60)),
];
/// Deep sleep (`State::sleep` 2 and 3): shown, never changed. The vendor app hides them on
/// magnetic boards and no changed value was tried live; a sleep write re-sends them as read.
const DEEP_SLEEP: [(&str, &str, usize); 2] = [
    ("deep_bt", "Deep sleep (Bluetooth)", 2),
    ("deep_rf", "Deep sleep (2.4\u{a0}GHz)", 3),
];

/// `1D preset 00 00`: 0 comfort, 1 sensitive, 2 gaming, 3 custom; keyboardDisable and
/// gamepadEnable always off.
pub fn encode_hall_preset(preset: u8) -> Option<Report> {
    (preset <= 3).then(|| packet(op::SET_HALL_PRESET, &[preset, 0, 0]))
}

pub const USERPIC_BYTES: usize = 128 * 3;
const USERPIC_PAGE: usize = 56;

/// Per-key colours (RGB per slot, slot = LED index) as 7 SET_USERPIC pages; mode 13 shows them.
/// They write flash, and stall the endpoint if repeated fast: `Link::write_pages` keeps
/// `UPLOAD_INTERVAL` between uploads.
pub fn encode_userpic(colors: &[[u8; 3]; 128]) -> Vec<Report> {
    let blob: Vec<u8> = colors.iter().flatten().copied().collect();
    let len = (USERPIC_BYTES as u16).to_le_bytes();
    blob.chunks(USERPIC_PAGE)
        .enumerate()
        .map(|(page, data)| {
            let mut r = packet(op::SET_USERPIC, &[0, len[0], len[1], page as u8, 0, 0]);
            r[8..8 + data.len()].copy_from_slice(data);
            r
        })
        .collect()
}

/// The screen: 128 × 128 RGB565, five stored picture slots.
pub const SCREEN_SIDE: usize = 128;
pub const SCREEN_SLOTS: u8 = 5;
const FRAME_BYTES: usize = SCREEN_SIDE * SCREEN_SIDE * 2;
const SCREEN_PAGE: usize = 56;

/// A still picture for stored slot 0..=4: the `0xA5` announce and its `0x25` pages. `pixels`
/// is row-major (`y * 128 + x`).
pub fn encode_still(slot: u8, pixels: &[Rgb]) -> Option<(Report, Vec<Report>)> {
    if slot >= SCREEN_SLOTS {
        return None;
    }
    Some((
        screen_announce(slot, 1, 0),
        screen_pages(slot, 1, 0, pixels)?,
    ))
}

/// The `0xA5` announce. For a still, `index` is its slot, with 1 frame and no delay.
/// shortcut: always the full 128×128 box, not the vendor's box around non-black pixels; trim it
/// if uploads get slow or GIFs run short of flash.
fn screen_announce(index: u8, frames: u8, delay: u8) -> Report {
    let len = (FRAME_BYTES as u32).to_le_bytes();
    let mut start = packet(op::SCREEN_START, &[index, frames, delay, len[0], len[1], 0]);
    start[8..16].copy_from_slice(&[0, 0, 128, 128, 0, 0, 0, 0]); // box low bytes, then high
    start[16..18].copy_from_slice(&len[2..4]);
    start
}

/// One frame's `0x25` pages, numbered from 0: the stream goes column by column, RGB565 high
/// byte first. `None` unless `pixels` fill the screen.
fn screen_pages(index: u8, frames: u8, delay: u8, pixels: &[Rgb]) -> Option<Vec<Report>> {
    if pixels.len() != SCREEN_SIDE * SCREEN_SIDE {
        return None;
    }
    let stream: Vec<u8> = (0..SCREEN_SIDE)
        .flat_map(|x| (0..SCREEN_SIDE).map(move |y| pixels[y * SCREEN_SIDE + x]))
        .flat_map(|[r, g, b]| {
            (u16::from(r >> 3) << 11 | u16::from(g >> 2) << 5 | u16::from(b >> 3)).to_be_bytes()
        })
        .collect();
    let pages = stream
        .chunks(SCREEN_PAGE)
        .enumerate()
        .map(|(i, data)| {
            let i = (i as u16).to_le_bytes();
            let n = data.len() as u8;
            let mut r = packet(op::SCREEN_DATA, &[index, frames, delay, i[0], i[1], n]);
            r[8..8 + data.len()].copy_from_slice(data);
            r
        })
        .collect();
    Some(pages)
}

/// The data length an announce gives: bytes 4..6 and 16..18, little-endian.
fn screen_len(r: &Report) -> usize {
    u32::from_le_bytes([r[4], r[5], r[16], r[17]]) as usize
}

/// The whole upload, checked before its first byte goes out: every page in order, of the
/// announce's slot, count and delay, 56 bytes each but the last, adding up to the length.
pub fn screen_upload_ok(start: &Report, pages: &[Report]) -> bool {
    let len = screen_len(start);
    let count = len.div_ceil(SCREEN_PAGE);
    start[0] == op::SCREEN_START
        && payload_ok(start)
        && pages.len() == count
        && pages.iter().enumerate().all(|(i, p)| {
            let want = if i + 1 == count {
                len - SCREEN_PAGE * i
            } else {
                SCREEN_PAGE
            };
            p[0] == op::SCREEN_DATA
                && payload_ok(p)
                && p[1..4] == start[1..4]
                && usize::from(u16::from_le_bytes([p[4], p[5]])) == i
                && usize::from(p[6]) == want
        })
}

/// One key cap for the per-key widget. x/y/w/h in key units (1.0 = one key), x/y top-left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyCap {
    pub label: &'static str,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Matrix slot `column * 6 + row`: the USERPIC colour index and the keymap slot.
    pub led_index: u8,
}

/// A key's side and label: left or right where two keys share a label (Shift, Ctrl, Alt).
fn key_label(slot: usize) -> Option<(&'static str, &'static str)> {
    let k = KEYS.iter().find(|k| usize::from(k.led_index) == slot)?;
    let twins: Vec<_> = KEYS.iter().filter(|o| o.label == k.label).collect();
    let side = match twins.len() {
        2 if twins.iter().all(|o| o.x >= k.x) => "left ",
        2 => "right ",
        _ => "",
    };
    Some((side, k.label))
}

/// A key's name for messages: `The "F10" key`, `The left "Shift" key`; `This key` for a slot
/// that isn't a key. `The knob` for its press and turns.
fn key_name(slot: usize) -> String {
    if KNOB.iter().any(|k| usize::from(k.2) == slot) {
        return "The knob".into();
    }
    key_label(slot).map_or("This key".into(), |(side, label)| {
        format!("The {side}\"{label}\" key")
    })
}

const fn k(label: &'static str, x: f32, y: f32, w: f32, led_index: u8) -> KeyCap {
    KeyCap {
        label,
        x,
        y,
        w,
        h: 1.0,
        led_index,
    }
}

/// 75% ANSI, 81 keys; slots read from this board's keymap, LED index = slot (seen by the user).
/// Positions follow the vendor app's drawing of this board (its key rectangles at 35 px per key):
/// a 0.25 gap under the F row, the nav column at 15.375 and the arrow cluster 0.125 right and
/// 0.25 down. The knob (press = slot 53, turns = slots 90/91, top right) has no LED and is not
/// listed.
pub const KEYS: &[KeyCap] = &[
    k("Esc", 0.0, 0.0, 1.0, 0),
    k("F1", 1.25, 0.0, 1.0, 6),
    k("F2", 2.25, 0.0, 1.0, 12),
    k("F3", 3.25, 0.0, 1.0, 18),
    k("F4", 4.25, 0.0, 1.0, 24),
    k("F5", 5.5, 0.0, 1.0, 30),
    k("F6", 6.5, 0.0, 1.0, 36),
    k("F7", 7.5, 0.0, 1.0, 42),
    k("F8", 8.5, 0.0, 1.0, 48),
    k("F9", 9.75, 0.0, 1.0, 54),
    k("F10", 10.75, 0.0, 1.0, 60),
    k("F11", 11.75, 0.0, 1.0, 66),
    k("F12", 12.75, 0.0, 1.0, 72),
    k("`", 0.0, 1.25, 1.0, 1),
    k("1", 1.0, 1.25, 1.0, 7),
    k("2", 2.0, 1.25, 1.0, 13),
    k("3", 3.0, 1.25, 1.0, 19),
    k("4", 4.0, 1.25, 1.0, 25),
    k("5", 5.0, 1.25, 1.0, 31),
    k("6", 6.0, 1.25, 1.0, 37),
    k("7", 7.0, 1.25, 1.0, 43),
    k("8", 8.0, 1.25, 1.0, 49),
    k("9", 9.0, 1.25, 1.0, 55),
    k("0", 10.0, 1.25, 1.0, 61),
    k("-", 11.0, 1.25, 1.0, 67),
    k("=", 12.0, 1.25, 1.0, 73),
    k("Backspace", 13.0, 1.25, 2.0, 79),
    k("Del", 15.375, 1.25, 1.0, 85),
    k("Tab", 0.0, 2.25, 1.5, 2),
    k("Q", 1.5, 2.25, 1.0, 8),
    k("W", 2.5, 2.25, 1.0, 14),
    k("E", 3.5, 2.25, 1.0, 20),
    k("R", 4.5, 2.25, 1.0, 26),
    k("T", 5.5, 2.25, 1.0, 32),
    k("Y", 6.5, 2.25, 1.0, 38),
    k("U", 7.5, 2.25, 1.0, 44),
    k("I", 8.5, 2.25, 1.0, 50),
    k("O", 9.5, 2.25, 1.0, 56),
    k("P", 10.5, 2.25, 1.0, 62),
    k("[", 11.5, 2.25, 1.0, 68),
    k("]", 12.5, 2.25, 1.0, 74),
    k("\\", 13.5, 2.25, 1.5, 80),
    k("PgUp", 15.375, 2.25, 1.0, 86),
    k("Caps", 0.0, 3.25, 1.75, 3),
    k("A", 1.75, 3.25, 1.0, 9),
    k("S", 2.75, 3.25, 1.0, 15),
    k("D", 3.75, 3.25, 1.0, 21),
    k("F", 4.75, 3.25, 1.0, 27),
    k("G", 5.75, 3.25, 1.0, 33),
    k("H", 6.75, 3.25, 1.0, 39),
    k("J", 7.75, 3.25, 1.0, 45),
    k("K", 8.75, 3.25, 1.0, 51),
    k("L", 9.75, 3.25, 1.0, 57),
    k(";", 10.75, 3.25, 1.0, 63),
    k("'", 11.75, 3.25, 1.0, 69),
    k("Enter", 12.75, 3.25, 2.25, 81),
    k("PgDn", 15.375, 3.25, 1.0, 87),
    k("Shift", 0.0, 4.25, 2.25, 4),
    k("Z", 2.25, 4.25, 1.0, 16),
    k("X", 3.25, 4.25, 1.0, 22),
    k("C", 4.25, 4.25, 1.0, 28),
    k("V", 5.25, 4.25, 1.0, 34),
    k("B", 6.25, 4.25, 1.0, 40),
    k("N", 7.25, 4.25, 1.0, 46),
    k("M", 8.25, 4.25, 1.0, 52),
    k(",", 9.25, 4.25, 1.0, 58),
    k(".", 10.25, 4.25, 1.0, 64),
    k("/", 11.25, 4.25, 1.0, 70),
    k("Shift", 12.25, 4.25, 1.75, 76),
    k("Up", 14.125, 4.5, 1.0, 82),
    k("End", 15.375, 4.25, 1.0, 88),
    k("Ctrl", 0.0, 5.25, 1.25, 5),
    k("Win", 1.25, 5.25, 1.25, 17),
    k("Alt", 2.5, 5.25, 1.25, 23),
    k("Space", 3.75, 5.25, 6.25, 41),
    k("Alt", 10.0, 5.25, 1.0, 59),
    k("Fn", 11.0, 5.25, 1.0, 65),
    k("Ctrl", 12.0, 5.25, 1.0, 71),
    k("Left", 13.125, 5.5, 1.0, 77),
    k("Down", 14.125, 5.5, 1.0, 83),
    k("Right", 15.125, 5.5, 1.0, 89),
];

// ---- Driver ----------------------------------------------------------------------------

use super::{backup_root, write_backup};
use crate::model::{
    Action, Control, Device, DeviceKind, Key, Kind, Macro, MacroSize, Rgb, Scene, ScenePlan, Step,
    StepKind, Value, after_write, is_refusal, refusal,
};
use crate::transport::hidraw::{self, Hidraw};
use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant};

mod animation;

/// The reply is ready about 100 ms after the request.
const REPLY_DELAY: Duration = Duration::from_millis(100);
const GAP: Duration = Duration::from_millis(20);
/// Quiet before a SET (OpenRGB's Akko pacing, and the vendor's 500 ms before 0x07).
const PRE_SET: Duration = Duration::from_millis(500);
/// Total silence after a SET, reads included. A read 0.5 s after a 0x07 worked but the next
/// transfer stalled the endpoint until a replug (2026-12-21, #11), so the board gets 2 s.
const POST_SET: Duration = Duration::from_secs(2);
/// Multi-page uploads (per-key picture): pages 100 ms apart, at most one upload per 10 s.
/// Faster cadences stalled the endpoint on other boards of this family.
const PAGE_GAP: Duration = Duration::from_millis(100);
const UPLOAD_INTERVAL: Duration = Duration::from_secs(10);
const TOO_SOON: &str = "wait 10 s after an upload, then try again";
/// Silence after a factory reset: its ~4 s with room to spare (the board may re-enumerate).
const RESET_QUIET: Duration = Duration::from_secs(8);
/// A screen announce is answered 100 ms later. It goes out at most 10 times in all (the vendor
/// app resends it up to 10 times, so 11).
const SCREEN_READY_DELAY: Duration = Duration::from_millis(100);
const SCREEN_READY_TRIES: usize = 10;
/// Between picture pages: 20× the vendor's 1 ms, the gap of the first upload on this board
/// (picture 1, 2026-12-22, read-back unchanged). Never below 10 ms, the gap tejmar tested.
const SCREEN_GAP: Duration = Duration::from_millis(20);

/// Opcodes the driver may send. Everything else is refused before it reaches the wire:
/// unknown opcodes can be live writes on this firmware family (boot, erase, calibration).
const READS: &[u8] = &[
    0x8F, 0x80, 0x84, 0x85, 0x86, 0x87, 0x89, 0x90, 0x8B, 0x8C, 0x91, 0x92, 0x97, 0x9D,
];
/// Writes this driver may send: lighting (read back by 0x87), options (0x86), single keymap
/// slots of the two user layers (0x13) and the Fn layer (0x15, both read back by 0x89/0x90),
/// macros (0x16, read back by 0x8B), the Hall key record and preset (0x9D; values
/// write-only), the active key layer (0x05, read back by 0x85), debounce (0x11, by 0x91) and
/// the sleep times (0x12, by 0x92).
/// `payload_ok` refuses the dangerous variants of each.
const WRITES: &[u8] = &[
    op::SET_LEDPARAM,
    op::SET_KBOPTION,
    op::SET_KEY_SLOT,
    op::SET_FN_SLOT,
    op::SET_MACRO,
    op::SET_HALL_KEY,
    op::SET_HALL_PRESET,
    op::SET_PROFILE,
    op::SET_DEBOUNCE,
    op::SET_SLEEP,
    op::SET_CLOCK,
];
/// Multi-page uploads, sent only through `Link::write_pages` (per-key picture, flash).
const UPLOADS: &[u8] = &[op::SET_USERPIC];

/// Effect type per wire number (from the vendor app's effect types), in the Effect choice's
/// order. 13 shows the stored per-key picture. 20–22 need a host stream and are not offered.
const EFFECTS: &[(u8, &str)] = &[
    (1, "Static"),
    (2, "Breathing"),
    (3, "Spectrum cycle"),
    (4, "Wave"),
    (5, "Ripple"),
    (6, "Raindrops"),
    (7, "Snake"),
    (8, "Reactive"),
    (9, "Converge"),
    (10, "Sine wave"),
    (11, "Kaleidoscope"),
    (12, "Line wave"),
    (13, "Per-key picture"),
    (14, "Laser"),
    (15, "Circle wave"),
    (16, "Random colours"),
    (17, "Rain down"),
    (18, "Meteor"),
    (19, "Reactive off"),
];

/// The flags low nibble, confirmed on this board with the Fn+→ cycle: 0..=6 presets,
/// 7 the packet's RGB, 8 rainbow.
const COLOUR_MODES: &[&str] = &[
    "Red", "Orange", "Yellow", "Green", "Cyan", "Blue", "Magenta", "Custom", "Rainbow",
];
const CUSTOM: usize = 7;
const RAINBOW: usize = 8;

/// Options bitfield (GET 0x86 byte 2), confirmed live with Fn+Win and Fn+X.
const OPT_WIN_LOCK: u8 = 0x01;
const OPT_BACKLIGHT_OFF: u8 = 0x10;
/// Locks the whole keyboard; never sent.
const OPT_KEYBOARD_LOCK: u8 = 0x80;

/// Raw feature-report access to the vendor interface.
pub trait Transport {
    /// The keyboard was unplugged since the open.
    fn gone(&self) -> bool {
        false
    }
    fn set(&mut self, report: &Report) -> io::Result<()>;
    fn get(&mut self) -> io::Result<Report>;
}

impl Transport for Hidraw {
    fn gone(&self) -> bool {
        Hidraw::gone(self)
    }
    fn set(&mut self, report: &Report) -> io::Result<()> {
        let mut buf = [0u8; REPORT_LEN + 1]; // report id 0, then the 64 bytes
        buf[1..].copy_from_slice(report);
        self.send_feature(&buf)
    }
    fn get(&mut self) -> io::Result<Report> {
        let mut buf = [0u8; REPORT_LEN + 1];
        let n = self.get_feature(&mut buf)?;
        if n != buf.len() {
            return Err(io::Error::other(format!("short feature report: {n} bytes")));
        }
        Ok(buf[1..].try_into().expect("64 bytes"))
    }
}

pub trait Clock {
    fn now(&self) -> Duration;
    fn sleep(&mut self, d: Duration);
    /// How long the computer has been suspended since it started; `now` doesn't count it.
    fn asleep(&self) -> Duration;
}

#[derive(Clone, Copy)]
pub struct SystemClock(Instant);

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d)
    }
    fn asleep(&self) -> Duration {
        crate::resume::asleep()
    }
}

/// Pacing state, in the clock's time. It outlives a link: a reopen after an error resumes it,
/// so the silence after a SET and the upload cooldown still hold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pacing {
    /// No transfer may start before this.
    pub quiet_until: Duration,
    pub last_transfer: Duration,
    /// When the last multi-page upload started (per-key picture) or ended (screen picture);
    /// `None` before the first.
    pub last_upload: Option<Duration>,
}

/// The only path to the wire: checks every opcode and enforces the pacing above.
pub struct Link<T, C> {
    transport: T,
    clock: C,
    pacing: Pacing,
}

impl<T: Transport, C: Clock> Link<T, C> {
    pub fn new(transport: T, clock: C) -> Self {
        Self::resume(transport, clock, Pacing::default())
    }

    /// A link that continues an earlier link's pacing (same clock epoch).
    pub fn resume(transport: T, clock: C, pacing: Pacing) -> Self {
        Self {
            transport,
            clock,
            pacing,
        }
    }

    pub fn pacing(&self) -> Pacing {
        self.pacing
    }

    fn wait_until(&mut self, t: Duration) {
        let now = self.clock.now();
        if now < t {
            self.clock.sleep(t - now);
        }
    }

    /// A GET: request, then the reply, which must echo the opcode.
    pub fn query(&mut self, request: &Report) -> io::Result<Report> {
        allowed(request, READS)?;
        self.wait_until(self.pacing.quiet_until);
        let reply = self.transport.set(request).and_then(|()| {
            self.clock.sleep(REPLY_DELAY);
            self.transport.get()
        });
        self.pacing.last_transfer = self.clock.now(); // a failed read counts too (#461)
        let reply = reply?;
        self.clock.sleep(GAP);
        Ok(reply)
    }

    /// An auxiliary keymap write (#137), paced like `write`; `write` refuses these layers.
    pub fn write_binding(&mut self, report: &Report) -> io::Result<()> {
        Layer::Tap1.write_ok(report)?;
        self.send_set(report)
    }

    /// A SET, followed by `POST_SET` of silence.
    pub fn write(&mut self, report: &Report) -> io::Result<()> {
        allowed(report, WRITES)?;
        self.send_set(report)
    }

    fn send_set(&mut self, report: &Report) -> io::Result<()> {
        self.wait_until(
            self.pacing
                .quiet_until
                .max(self.pacing.last_transfer + PRE_SET),
        );
        let sent = self.transport.set(report);
        self.pacing.last_transfer = self.clock.now();
        self.pacing.quiet_until = self.pacing.last_transfer + POST_SET;
        sent
    }
}

impl<T: Transport, C: Clock> Link<T, C> {
    /// A multi-page SET (all pages one opcode): `PAGE_GAP` between pages, `POST_SET` of
    /// silence after the last, and at most one upload per `UPLOAD_INTERVAL`.
    pub fn write_pages(&mut self, pages: &[Report]) -> io::Result<()> {
        self.write_pages_from(pages, UPLOADS)
    }

    fn write_pages_from(&mut self, pages: &[Report], list: &[u8]) -> io::Result<()> {
        let opcode = pages.first().map(|p| p[0]);
        if pages.is_empty() || pages.iter().any(|p| Some(p[0]) != opcode) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pages of one opcode",
            ));
        }
        for p in pages {
            allowed(p, list)?;
        }
        let p = self.pacing;
        let earliest = p
            .last_upload
            .map_or(Duration::ZERO, |t| t + UPLOAD_INTERVAL);
        self.wait_until(p.quiet_until.max(p.last_transfer + PRE_SET).max(earliest));
        // the cooldown starts before the first page, so a failed upload still counts
        self.pacing.last_upload = Some(self.clock.now());
        for (i, p) in pages.iter().enumerate() {
            if i > 0 {
                self.clock.sleep(PAGE_GAP);
            }
            let sent = self.transport.set(p);
            self.pacing.last_transfer = self.clock.now();
            self.pacing.quiet_until = self.pacing.last_transfer + POST_SET;
            sent?;
        }
        Ok(())
    }
}

impl<T: Transport, C: Clock> Link<T, C> {
    /// The factory reset, `02` and nothing else: the only path for its opcode, with a frame it
    /// builds itself. Waits out the usual quiet, then holds `RESET_QUIET` of silence.
    pub fn factory_reset(&mut self) -> io::Result<()> {
        let report = packet(op::FACTORY_RESET, &[]);
        let p = self.pacing;
        self.wait_until(p.quiet_until.max(p.last_transfer + PRE_SET));
        let sent = self.transport.set(&report);
        self.pacing.last_transfer = self.clock.now();
        self.pacing.quiet_until = self.pacing.last_transfer + RESET_QUIET;
        sent
    }

    /// A screen picture: the `0xA5` announce until the board answers ready, then the `0x25`
    /// pages, only for an upload `screen_upload_ok` accepts. Shares the upload cooldown, counted
    /// from its end (the pages outlast `UPLOAD_INTERVAL`), and ends with `POST_SET` of silence.
    pub fn upload_screen(&mut self, start: &Report, pages: &[Report]) -> io::Result<()> {
        if !screen_upload_ok(start, pages) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "screen upload refused: not a whole still picture",
            ));
        }
        let p = self.pacing;
        let earliest = p
            .last_upload
            .map_or(Duration::ZERO, |t| t + UPLOAD_INTERVAL);
        self.wait_until(p.quiet_until.max(p.last_transfer + PRE_SET).max(earliest));
        let sent = self.send_screen(start, pages);
        self.pacing.last_transfer = self.clock.now();
        self.pacing.last_upload = Some(self.pacing.last_transfer);
        self.pacing.quiet_until = self.pacing.last_transfer + POST_SET;
        sent
    }

    /// The `0xA5` announce until the board answers ready, and the pause after it.
    /// shortcut: for Picture 2 the request itself begins like a "ready", so one that came back
    /// unanswered would pass; compare the whole reply once a real one has been recorded.
    fn announce_screen(&mut self, start: &Report) -> io::Result<()> {
        let mut ready = false;
        for attempt in 0..SCREEN_READY_TRIES {
            if attempt > 0 {
                self.clock.sleep(SCREEN_READY_DELAY); // resend after 100 ms
            }
            self.transport.set(start)?;
            self.clock.sleep(SCREEN_READY_DELAY);
            let reply = self.transport.get()?;
            ready = reply[0] == op::SCREEN_START && reply[1] == 1;
            if ready {
                break;
            }
        }
        if !ready {
            return Err(io::Error::other("the screen never answered ready"));
        }
        self.clock.sleep(SCREEN_READY_DELAY);
        Ok(())
    }

    fn send_screen(&mut self, start: &Report, pages: &[Report]) -> io::Result<()> {
        let asleep = self.clock.asleep();
        self.announce_screen(start)?;
        for (i, page) in pages.iter().enumerate() {
            if i > 0 {
                self.clock.sleep(SCREEN_GAP);
            }
            // the keyboard may have lost power, and with it the pages so far
            if self.clock.asleep().saturating_sub(asleep) > Duration::from_millis(100) {
                return Err(io::Error::other(
                    "the computer was suspended, so the picture may be incomplete: send it again",
                ));
            }
            self.transport.set(page)?;
        }
        Ok(())
    }
}

fn allowed(report: &Report, list: &[u8]) -> io::Result<()> {
    if list.contains(&report[0]) && payload_ok(report) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("opcode {:#04x} is not allowed on this keyboard", report[0]),
    ))
}

/// Variants that are never sent even for an allowed opcode.
fn payload_ok(r: &Report) -> bool {
    match r[0] {
        // some yc500 images have no mode range guard
        op::SET_LEDPARAM => r[1] <= 31,
        op::SET_KBOPTION => r[2] & OPT_KEYBOARD_LOCK == 0,
        // keyboardDisable and gamepadEnable may stop typing
        op::SET_HALL_PRESET => r[1] <= 3 && r[2..7] == [0; 5],
        // one key's record on layer 0, or on layer 4 for Normal and rapid trigger only (byte 5 =
        // 0, never apply-to-all): an offered mode, travel and RT in the vendor ranges, a dead zone of 1..
        // (0 may read every key as bottomed out), a mod-tap hold time of 1..=100 (byte 16), the
        // DKS bytes (11..16) only in DKS mode, and nothing in the gamepad pairs (17..25). Esc and
        // Fn take Normal or rapid trigger only: our own safety rule (the vendor special-cases Fn
        // inside these modes instead), as a latched or mod-tap Fn turns later presses into Fn
        // combos and Fn+Space held resets
        op::SET_HALL_KEY => {
            (r[1] == 0 || r[1] == 4 && r[3] & 0x7F == 0)
                && r[2] == 1
                && MODE_BYTES.contains(&r[3])
                && (![0, 65].contains(&r[6]) || r[3] & 0x7F == 0)
                && r[4] <= 39
                && r[5] == 0
                && KEYS.iter().any(|k| k.led_index == r[6])
                && r[8] <= 39
                && (2..=25).contains(&r[9])
                && (2..=25).contains(&r[10])
                && dks_bytes_ok(r)
                && (1..=100).contains(&r[16])
                && r[17..25] == [0; 8]
                && (1..=39).contains(&r[25])
                && r[26..].iter().all(|b| *b == 0)
        }
        // shortcut: Esc and Fn keep their actions until the remap editor (#58) has a recovery
        // path; losing Fn loses the Fn layer
        // only the user layers (0 and 4); 1..3 and 5..7 hold DKS, mod-tap and toggle bindings
        op::SET_KEY_SLOT => {
            (r[1] == 0 || r[1] == 4)
                && r[2] <= 127
                && knob_ok(r)
                && match r[2] {
                    0 => r[8..12] == [0x00, 0x00, 0x29, 0x00],
                    65 => r[8..12] == [0x0A, 0x01, 0x00, 0x00],
                    _ => true,
                }
        }
        // the one Fn layer (index 0); its Fn-key slot stays empty, as the vendor leaves it
        // nor Fn or right Fn bindings, nor edits of the knob's turns, which the vendor refuses
        op::SET_FN_SLOT => {
            r[1] == 0
                && r[2] <= 127
                && (r[2] != 65 || r[8..12] == [0, 0, 0, 0])
                && !matches!(r[8..10], [0x0A, 0x01])
                && r[2] != 90
                && r[2] != 91
                && knob_ok(r)
        }
        // the two user layers only
        op::SET_PROFILE => (r[1] == 0 || r[1] == 4) && r[2..7] == [0; 5],
        // a still picture, one full frame to slot 0..=4 (frame count 1, delay 0)
        op::SCREEN_START => {
            r[1] < SCREEN_SLOTS
                && r[2..4] == [1, 0]
                && r[6] == 0
                && screen_len(r) == FRAME_BYTES
                && r[8..16] == [0, 0, 128, 128, 0, 0, 0, 0]
                && r[18..].iter().all(|b| *b == 0)
        }
        op::SCREEN_DATA => {
            let n = usize::from(r[6]);
            r[1] < SCREEN_SLOTS
                && r[2..4] == [1, 0]
                && usize::from(u16::from_le_bytes([r[4], r[5]])) < FRAME_BYTES.div_ceil(SCREEN_PAGE)
                && (1..=SCREEN_PAGE).contains(&n)
                && r[8 + n..].iter().all(|b| *b == 0)
        }
        op::SET_CLOCK => {
            let year = u16::from_be_bytes([r[8], r[9]]);
            r[1..7] == [0; 6]
                && (2000..=2099).contains(&year)
                && (1..=12).contains(&r[10])
                && (1..=31).contains(&r[11])
                && r[12] < 24
                && r[13] < 60
                && r[14] < 60
                && r[15..].iter().all(|b| *b == 0)
        }
        op::SET_DEBOUNCE => r[1] == 0 && (1..=10).contains(&r[2]) && r[3..7] == [0; 4],
        // four u16 LE seconds at 8..16, each 0 (never, re-sent as the board holds it) or
        // 1..=60 min;
        // all zero would turn every sleep off and is never sent
        op::SET_SLEEP => {
            let secs: Vec<u16> = r[8..16]
                .chunks(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            r[1..7] == [0; 6]
                && secs.iter().all(|s| *s == 0 || (60..=3600).contains(s))
                && secs.iter().any(|s| *s != 0)
                && r[16..].iter().all(|b| *b == 0)
        }
        // macro pages: slot 0..49, page 0..4 (256 bytes), 56 bytes each, last-page flag 0/1
        op::SET_MACRO => {
            r[1] < MACRO_SLOTS && r[2] <= 4 && r[3] == 56 && r[4] <= 1 && r[5..7] == [0, 0]
        }
        _ => true,
    }
}

/// The knob (press 53, turns 90/91) takes neither Fn, right Fn nor "while held" macros, which
/// the vendor app refuses there: a turn has no release.
fn knob_ok(r: &Report) -> bool {
    ![53, 90, 91].contains(&r[2])
        || !(matches!(r[8..10], [0x0A, 0x01]) || matches!(r[8..12], [0x09, 0x02, _, 0]))
}

/// The settings reads whose real answer can be equal to the request, as the board answers in the
/// request's buffer, checksum included: OS detection off, and a 0 for the debounce or the report
/// rate, if it ever has one. A returned request is taken for the answer there: no write is built
/// from them.
const LIKE_THE_REQUEST: [u8; 3] = [op::GET_AUTO_OS, op::GET_DEBOUNCE, op::GET_REPORT_RATE];

/// One settings read. A request that comes back instead of the answer isn't one, except for
/// `LIKE_THE_REQUEST`. 0x86 with all options off and 0x85 on key layer 1 are equal to it too, and
/// are asked twice: writes depend on them (the switch preset goes to the active layer, #575).
fn get<T: Transport, C: Clock>(link: &mut Link<T, C>, opcode: u8) -> io::Result<Report> {
    let request = packet(opcode, &[]);
    let mut reply = link.query(&request)?;
    if reply == request && [op::GET_KBOPTION, op::GET_PROFILE].contains(&opcode) {
        // asked again once the board has answered something else
        get(link, op::GET_REV)?;
        reply = link.query(&request)?;
    } else if reply == request && !LIKE_THE_REQUEST.contains(&opcode) {
        return Err(io::Error::other(format!("no reply to {opcode:#04x}")));
    }
    check_echo(&reply, opcode).copied().ok_or_else(|| {
        io::Error::other(format!(
            "no reply to {opcode:#04x} (stale {:#04x})",
            reply[0]
        ))
    })
}

/// A raw page (keymap, Fn layer, macro): no opcode echo, so it is read twice after a 0x80
/// sentinel and refused if it equals the sentinel, its own request, or the other read.
pub fn read_page<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    opcode: u8,
    a: u8,
    b: u8,
) -> io::Result<Report> {
    let sentinel = link.query(&packet(op::GET_REV, &[]))?;
    let request = packet(opcode, &[a, b]);
    let first = link.query(&request)?;
    let second = link.query(&request)?;
    if first != second || first == sentinel || first == request {
        return Err(io::Error::other(format!(
            "no reliable reply to {opcode:#04x} {a} {b}"
        )));
    }
    Ok(first)
}

/// Checks that the board is the AK820 MAX and reads its firmware revision.
pub fn identify<T: Transport, C: Clock>(link: &mut Link<T, C>) -> io::Result<String> {
    let id = decode_identify(&get(link, op::IDENTIFY)?).unwrap_or_default();
    if id != DEVICE_ID {
        // Other boards share this USB id and opcodes mean other registers there.
        return Err(refusal(
            io::ErrorKind::Unsupported,
            format!(
                "This keyboard isn't supported: it only shares its USB number with the AK820 \
                 MAX. Nothing was changed on it. (Board id {id})"
            ),
        ));
    }
    Ok(decode_revision(&get(link, op::GET_REV)?).unwrap_or_default())
}

/// Everything the board reports, read in one pass.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub led: LedParam,
    /// GET 0x86 bytes 2..=4: option bits, Fn-matrix flag, power save.
    pub options: [u8; 3],
    pub debounce: u8,
    /// Seconds (0 = never): light sleep BT, light sleep 2.4G, deep sleep BT, deep sleep 2.4G.
    pub sleep: [u16; 4],
    pub auto_os: bool,
    /// Hall-effect preset (0x9D): 0 comfort, 1 sensitive, 2 gaming, 3 custom.
    pub hall_preset: u8,
    /// Report-rate code (0x84): 1 = 1000 Hz, 2 = 500, 4 = 250, 8 = 125.
    pub report_rate: u8,
    /// Active keymap layer (0x85): 0 = UI layer 1, 4 = UI layer 2.
    pub profile: u8,
}

pub fn read_state<T: Transport, C: Clock>(link: &mut Link<T, C>) -> io::Result<State> {
    let led = decode_ledparam(&get(link, op::GET_LEDPARAM)?).expect("echo checked");
    let o = get(link, op::GET_KBOPTION)?;
    let debounce = get(link, op::GET_DEBOUNCE)?[2];
    let sleep = decode_sleep(&get(link, op::GET_SLEEP)?);
    let auto_os = get(link, op::GET_AUTO_OS)?[1] == 1;
    let hall_preset = get(link, op::GET_HALL_PRESET)?[1];
    let report_rate = get(link, op::GET_REPORT_RATE)?[2];
    let profile = get(link, op::GET_PROFILE)?[1];
    Ok(State {
        led,
        options: [o[2], o[3], o[4]],
        debounce,
        sleep,
        auto_os,
        hall_preset,
        report_rate,
        profile,
    })
}

/// The colour choice for `led`, or `None` where the mode has no colour or the value is unknown.
fn colour_index(led: &LedParam) -> Option<usize> {
    let nibble = usize::from(led.flags & 0x0F);
    match led.mode {
        3 | 13 | 21 => None,
        // the music modes invert the nibble: 0 rainbow, 4 fixed colour
        20 | 22 => match nibble {
            0 => Some(RAINBOW),
            4 => Some(CUSTOM),
            _ => None,
        },
        _ => (nibble < COLOUR_MODES.len()).then_some(nibble),
    }
}

/// Speed shown 0 (slow) ..= 4 (fast) for wire 4 ..= 0, the range the vendor app writes
/// (wire = 4 − speed). Wire 5, another firmware family's scale, shows as unknown; the control
/// never sends it, and the board's own value passes through other changes.
fn speed_from_wire(wire: u8) -> f32 {
    if wire <= 4 {
        f32::from(4 - wire)
    } else {
        f32::NAN
    }
}

/// The direction options of an effect (flags high nibble), from the vendor app's effect table.
pub fn direction_options(mode: u8) -> &'static [&'static str] {
    match mode {
        4 => &["Right", "Left", "Down", "Up"],
        7 => &["Zig-zag", "Return"],
        11 => &["Outwards", "Inwards"],
        12 => &["Right", "Left"],
        15 => &["Anticlockwise", "Clockwise"],
        // the per-key picture effect: its option picks stored picture 1, 2 or 3
        13 => &["Picture 1", "Picture 2", "Picture 3"],
        _ => &[],
    }
}

/// The id of the direction control for effect `mode`: "direction@4". The same option number
/// means something else on another effect (a stored picture on the per-key one), so the id says
/// which effect was shown.
fn direction_control(mode: u8) -> String {
    format!("direction@{mode}")
}

/// Effects without a speed, and without a colour choice.
const NO_SPEED: &[u8] = &[1, 13];
const NO_COLOUR: &[u8] = &[3, 13, 21];

fn keys() -> Vec<Key> {
    KEYS.iter()
        .map(|k| Key {
            label: k.label.into(),
            x: k.x,
            y: k.y,
            w: k.w,
            h: k.h,
            led_index: k.led_index.into(),
        })
        .collect()
}

fn slider(value: f32, max: f32) -> Kind {
    Kind::Slider {
        value,
        min: 0.0,
        max,
        step: 1.0,
        unit: String::new(),
    }
}

fn choice(options: impl IntoIterator<Item = impl Into<String>>, index: Option<usize>) -> Kind {
    Kind::Choice {
        options: options.into_iter().map(Into::into).collect(),
        index,
    }
}

/// What the host keeps for state the board can't report back.
#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    /// The per-key picture being edited, by slot (`None` = not known yet; filled from the
    /// stored picture before an upload, never sent as black).
    pub picture: Vec<Option<Rgb>>,
    /// False within `UPLOAD_INTERVAL` of the last upload.
    pub upload_ready: bool,
    /// Key layer 1's Hall settings written per slot this session (write-only on firmware 1.13).
    pub hall: Vec<Option<HallKey>>,
    /// Key layer 2's, Normal and rapid trigger only (#285).
    pub hall2: Vec<Option<HallKey>>,
    /// `hall_last` for key layer 2, as `load_values` has it: no marks there, as no key modes.
    pub hall2_last: Vec<Option<HallKey>>,
    /// The switch settings an earlier run or a change before a failed one set, by slot: shown
    /// and built on where `hall` has none.
    pub hall_last: Vec<Option<HallKey>>,
    /// Each effect's settings as last read or last written (`remember`), by mode number: the
    /// board keeps one set per effect.
    pub modes: Vec<Option<LedParam>>,
    /// Which stored picture `picture` belongs to (picture mode's flags high nibble): 0 until
    /// picture mode is seen, as the effect starts with picture 1.
    pub picture_number: u8,
    /// The colours not uploaded yet, by picture number: only the keys the user set, so the
    /// others are read again when their picture is back. Any picture's stay until its upload.
    pub edits: BTreeMap<u8, Vec<Option<Rgb>>>,
    /// The keyboard's own colours under `picture`, as last read or uploaded: an upload that would
    /// replace others is refused first. `None`: not read since the picture was chosen.
    pub picture_stored: Option<Vec<Rgb>>,
    /// Whether key layers 1 and 2 hold the same keymap (`None` until both are loaded).
    pub layers_same: Option<bool>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            picture: vec![None; 128],
            upload_ready: true,
            hall: vec![None; 128],
            hall2: vec![None; 128],
            hall2_last: vec![None; 128],
            hall_last: vec![None; 128],
            modes: vec![None; 32],
            picture_number: 0,
            edits: BTreeMap::new(),
            picture_stored: None,
            layers_same: None,
        }
    }
}

impl Host {
    /// Key layer 1's switch settings of a key as last set with this app.
    fn hall_key(&self, slot: usize) -> Option<HallKey> {
        self.hall_on(0).get(slot).copied().flatten()
    }

    /// The Hall settings of the key layer `profile` (0x85): a record carries every value of a
    /// key, so one layer's must never fill in the other's.
    fn hall_on(&self, profile: u8) -> Vec<Option<HallKey>> {
        let (now, last) = match profile {
            0 => (&self.hall, &self.hall_last),
            _ => (&self.hall2, &self.hall2_last),
        };
        now.iter().zip(last).map(|(n, l)| n.or(*l)).collect()
    }

    /// The picture shown changed since its last upload.
    fn unsaved(&self) -> bool {
        self.edits.contains_key(&self.picture_number)
    }

    /// Picture `number` as far as the user set it.
    fn edited(&self, number: u8) -> Vec<Option<Rgb>> {
        self.edits.get(&number).cloned().unwrap_or(vec![None; 128])
    }
}

/// One switch value of every key, by slot, to show: NaN for a key never set with this app.
fn hall_values(hall: &[Option<HallKey>], value: impl Fn(&HallKey) -> f32) -> Vec<f32> {
    hall.iter()
        .map(|k| k.as_ref().map_or(f32::NAN, &value))
        .collect()
}

fn per_key_value(
    hall: &[Option<HallKey>],
    value: impl Fn(&HallKey) -> f32,
    (min, max): (f32, f32),
    options: &[&str],
) -> Kind {
    Kind::PerKeyValue {
        keys: keys(),
        values: hall_values(hall, value),
        min,
        max,
        step: 0.1,
        unit: if options.is_empty() {
            "mm".into()
        } else {
            String::new()
        },
        options: options.iter().map(|o| o.to_string()).collect(),
    }
}

/// The DKS start point and trigger grid; values only for keys known to be in DKS.
fn dks_controls(host: &Host) -> Vec<Control> {
    let start = |k: &HallKey| {
        if k.mode == DKS {
            f32::from(k.dks_start + 2) / 10.0
        } else {
            f32::NAN // only a DKS key has a start point
        }
    };
    vec![
        Control::new(
            "hall_dks_start",
            "DKS start point",
            per_key_value(&host.hall_on(0), start, DKS_START, &[]),
        )
        .group("Switches"),
        Control::new(
            "hall_dks",
            "DKS actions",
            Kind::KeyGrid {
                keys: keys(),
                rows: (1..=4).map(|n| format!("Action {n}")).collect(),
                cols: DKS_STAGES.iter().map(|c| c.to_string()).collect(),
                options: DKS_EVENTS.iter().map(|c| c.to_string()).collect(),
                // a hold starting at the last stage never ends, nor a Keep holding before it
                allowed: vec![vec![], vec![], vec![0, 1, 2], vec![0, 1]],
                values: KEYS
                    .iter()
                    .map(|k| {
                        let key = host.hall_key(k.led_index.into());
                        let key = key.filter(|h| h.mode == DKS)?;
                        Some(dks_cells(key.dks_maps))
                    })
                    .collect(),
            },
        )
        .group("Switches")
        .help(
            "For keys in the DKS key mode. Action 1 is the key's action on Layer 1. Pick actions \
             2 to 4 under Keymap, in the maps named after them.",
        ),
    ]
}

const HALL_NOTE: &str = "The keyboard can't report these values, so the page shows the ones last \
                         set here. If a key shows \u{2014}, changing one of its values sets the \
                         others to the defaults.";

/// The controls for `state`, plus what the host keeps in `host`. Layer-0 controls are greyed
/// while the keyboard is on another layer.
pub fn controls_for(revision: &str, state: &State, host: &Host) -> Vec<Control> {
    let mut controls = all_controls(revision, state, host);
    let at = controls
        .iter()
        .position(|c| c.id == "hall_mt_time")
        .map_or(controls.len(), |i| i + 1);
    controls.splice(at..at, dks_controls(host));
    if state.hall_preset != CUSTOM_PRESET {
        // a per-key write switches the whole board to Custom, whose other keys are unknown
        for c in controls
            .iter_mut()
            .filter(|c| HALL_PER_KEY.contains(&c.id.as_str()))
        {
            c.enabled = false;
            c.unavailable = Some("pick the Custom preset on Layer 1 first".into());
        }
    }
    // always present, so the row keeps its controls (and open popups) across preset changes
    if let Some(at) = controls.iter().position(|c| c.id == "hall_preset") {
        let custom = state.hall_preset == CUSTOM_PRESET;
        let text = if custom {
            "As last set here"
        } else {
            "Pick the Custom preset on Layer 1 to use them"
        };
        // its help in every preset, so the rows below stay where they are
        let note =
            Control::new("hall_note", "Per-key values", Kind::Readout(text.into())).help(HALL_NOTE);
        controls.insert(at + 1, note.group("Switches"));
    }
    if state.profile != 0 {
        for c in &mut controls {
            if LAYER0_CONTROLS.contains(&c.id.as_str()) {
                c.enabled = false;
                if HALL_PER_KEY.contains(&c.id.as_str()) {
                    c.unavailable = Some("pick Layer 1 under \"Active key layer\" first".into());
                }
            } else if HALL_PER_KEY.contains(&c.id.as_str()) {
                // Layer 2's own ids: several keys arrive as one command each, with reads between
                // them that follow the board, so only the id says which layer was shown.
                c.id = c.id.replacen("hall_", "hall2_", 1);
            }
        }
    }
    controls
}

fn all_controls(revision: &str, state: &State, host: &Host) -> Vec<Control> {
    let led = &state.led;
    let effect = EFFECTS.iter().position(|(n, _)| *n == led.mode);
    let flags = state.options[0];
    let hall = &host.hall_on(state.profile);
    // Normal and Rapid trigger come first: key layer 2 has no other mode
    let hall_modes = if state.profile == 0 {
        &HALL_MODES[..]
    } else {
        &HALL_MODES[..2]
    };

    let preset = (state.hall_preset <= 3).then_some(usize::from(state.hall_preset));
    let rate = match state.report_rate {
        1 => "1000 Hz".into(),
        2 => "500 Hz".into(),
        4 => "250 Hz".into(),
        8 => "125 Hz".into(),
        n => format!("unknown ({n})"),
    };
    let readout =
        |id, label, text: String, group| Control::new(id, label, Kind::Readout(text)).group(group);
    let mut controls = vec![
        readout("firmware", "Firmware", revision.into(), "Device"),
        Control::new("screen_clock", "Sync screen clock", Kind::Action).group("Screen"),
        Control {
            enabled: host.upload_ready,
            ..Control::new(
                "screen_picture",
                "Stored pictures",
                Kind::Picture {
                    width: SCREEN_SIDE as u16,
                    height: SCREEN_SIDE as u16,
                    slots: (1..=SCREEN_SLOTS).map(|n| format!("Picture {n}")).collect(),
                },
            )
        }
        .group("Screen")
        .help(
            "Each picture is a page of its own on the keyboard (Fn + knob). An empty slot has no page.",
        ),
        readout(
            "screen_state",
            "Picture upload",
            if host.upload_ready {
                "Ready (overwrites, can't be read back)"
            } else {
                "Wait 10 s between uploads"
            }
            .into(),
            "Screen",
        ),
        Control::new(
            "backlight",
            "Backlight on",
            Kind::Toggle(Some(flags & OPT_BACKLIGHT_OFF == 0)),
        )
        .group("Lighting"),
        Control::new(
            "effect",
            "Effect",
            choice(EFFECTS.iter().map(|(_, n)| *n), effect),
        )
        .help(
            "Speed, colours and Direction are greyed out for effects without them. After a \
             restart of RGB GUI, an effect you switch to may not get its old settings back.",
        )
        .group("Lighting"),
        Control::new(
            "brightness",
            "Brightness",
            slider(f32::from(led.brightness), 4.0),
        )
        .group("Lighting"),
        Control {
            enabled: !NO_SPEED.contains(&led.mode),
            ..Control::new("speed", "Speed", slider(speed_from_wire(led.speed), 4.0))
        }
        .group("Lighting"),
        Control {
            enabled: !NO_COLOUR.contains(&led.mode),
            ..Control::new(
                "colour_mode",
                "Colour",
                choice(COLOUR_MODES.iter().copied(), colour_index(led)),
            )
        }
        .group("Lighting"),
        Control {
            enabled: !NO_COLOUR.contains(&led.mode),
            ..Control::new("colour", "Custom colour", Kind::Color(Some(led.rgb)))
        }
        .group("Lighting"),
        {
            let options = direction_options(led.mode);
            let index = usize::from(led.flags >> 4);
            Control {
                enabled: !options.is_empty(),
                ..Control::new(
                    &direction_control(led.mode),
                    if led.mode == 13 {
                        "Picture"
                    } else {
                        "Direction"
                    },
                    if options.is_empty() {
                        choice(["—"], None)
                    } else {
                        choice(
                            options.iter().copied(),
                            (index < options.len()).then_some(index),
                        )
                    },
                )
            }
            .group("Lighting")
        },
        Control::new(
            &picture_control("keys", host.picture_number),
            // with the colours, so it's right under any effect and while another one is fetched
            &format!("Key colours, {}", picture_name(host.picture_number)),
            Kind::PerKey {
                keys: keys(),
                colors: host.picture.clone(),
            },
        )
        .help(
            "The stored colours show while the effect is Per-key picture. Keys you don't paint \
             keep theirs.",
        )
        .group("Per-key colour"),
        Control {
            enabled: host.upload_ready && host.unsaved(),
            ..Control::new(
                &picture_control("keys_apply", host.picture_number),
                "Apply key colours",
                Kind::Action,
            )
        }
        .help(
            "Also switches the effect to Per-key picture, which has its own brightness. Greyed for \
             10\u{a0}s after each use, and after a picture or animation upload.",
        )
        .group("Per-key colour"),
        Control {
            enabled: host.unsaved(),
            ..Control::new(
                &picture_control("keys_discard", host.picture_number),
                "Discard key colours",
                Kind::Action,
            )
        }
        .help("Drops the colours not applied yet and shows the keyboard's own again.")
        .group("Per-key colour"),
        readout(
            "keys_state",
            "Key colours",
            {
                let now = if host.unsaved() {
                    "Unsaved changes"
                } else {
                    "Nothing to apply"
                };
                let others = host.edits.keys().filter(|n| **n != host.picture_number);
                let others: Vec<_> = others.map(|n| picture_name(*n)).collect();
                if others.is_empty() {
                    now.into()
                } else {
                    format!("{now}. Other unsaved: {}", others.join(", "))
                }
            },
            "Per-key colour",
        ),
        Control::new(
            "win_lock",
            "Win key lock",
            Kind::Toggle(Some(flags & OPT_WIN_LOCK != 0)),
        )
        .group("Keys"),
        Control::new(
            "layer",
            "Active key layer",
            choice(
                ["Layer 1", "Layer 2"],
                match state.profile {
                    0 => Some(0),
                    4 => Some(1),
                    _ => None,
                },
            ),
        )
        .group("Keys"),
        readout(
            "layer_keymap",
            "Layer 2 keymap",
            match host.layers_same {
                Some(true) => "Same as Layer 1",
                Some(false) => "Different from Layer 1",
                None => "Not loaded yet",
            }
            .into(),
            "Keys",
        ),
        readout(
            "layer_settings",
            "Layer 2 settings",
            "Preset, toggle, mod-tap and DKS: set on Layer 1".into(),
            "Keys",
        ),
        Control::new(
            "hall_preset",
            "Switch preset",
            choice(HALL_PRESETS, preset),
        )
        .group("Switches"),
        Control::new(
            "hall_mode",
            "Key mode",
            per_key_value(
                hall,
                |k| {
                    MODE_BYTES
                        .iter()
                        .position(|m| *m == k.mode)
                        .map_or(f32::NAN, |i| i as f32)
                },
                (0.0, hall_modes.len() as f32 - 1.0),
                hall_modes,
            ),
        )
        .group("Switches")
        // the same on both layers, so the rows below stay where they are
        .help(
            "Toggle (hold) keeps the key's Layer 1 action pressed until the next press; Toggle \
             (connect the dots) taps it over and over until then. DKS (dynamic keystroke, on \
             Layer 1) gives a key up to 4 actions along its travel.",
        ),
        Control::new(
            "hall_mt_time",
            "Mod-tap hold time",
            Kind::PerKeyValue {
                keys: keys(),
                values: hall_values(&host.hall_on(0), |k| f32::from(k.mod_tap) * 10.0),
                min: 10.0,
                max: 1000.0,
                step: 10.0,
                unit: "ms".into(),
                options: vec![],
            },
        )
        .group("Switches")
        .help(
            "Used by keys in the Mod-tap key mode. Held, a key does its Layer 1 action; tapped, \
             the one under \"Layer 1 taps\" in Keymap.",
        ),
        // the hold is layer 1's own action, so it stays the key's action (see plan_bindings)
        Control::new(
            "hall_mt_note",
            "Leaving mod-tap or DKS",
            Kind::Readout("Clears the extra actions (tap, DKS actions 2 to 4)".into()),
        )
        .group("Switches")
        .help(
            "The Layer 1 action stays. Between mod-tap and DKS, the tap (DKS action 2) stays too.",
        ),
        Control::new(
            "hall_actuation",
            "Actuation point",
            per_key_value(hall, |k| f32::from(k.actuation + 1) / 10.0, TRAVEL, &[]),
        )
        .group("Switches")
        .help("How far down a key has to go to count as pressed. Default: 1.9\u{a0}mm."),
        Control::new(
            "hall_release",
            "Release point",
            per_key_value(hall, |k| f32::from(k.release + 1) / 10.0, TRAVEL, &[]),
        )
        .group("Switches")
        .help("Where a key on its way back up counts as released. Default: 2.9\u{a0}mm."),
        Control::new(
            "hall_rt_press",
            "Rapid trigger, press",
            per_key_value(hall, |k| f32::from(k.rt_press) / 10.0, RT_STEP, &[]),
        )
        .group("Switches")
        .help(
            "Used by keys in the Rapid trigger key mode: a released key that goes down this far \
             counts as pressed again. Default: 0.2\u{a0}mm.",
        ),
        Control::new(
            "hall_rt_release",
            "Rapid trigger, release",
            per_key_value(hall, |k| f32::from(k.rt_release) / 10.0, RT_STEP, &[]),
        )
        .group("Switches")
        .help(
            "Used by keys in the Rapid trigger key mode: a pressed key that goes up this far \
             counts as released. Default: 0.2\u{a0}mm.",
        ),
        Control::new(
            "debounce",
            "Debounce",
            Kind::Slider {
                value: if (1..=10).contains(&state.debounce) {
                    f32::from(state.debounce)
                } else {
                    f32::NAN
                },
                min: 1.0,
                max: 10.0,
                step: 1.0,
                unit: String::new(),
            },
        )
        .group("System")
        .help("1 is the fastest, 10 the slowest."),
        readout("report_rate", "Report rate", rate, "System"),
        readout(
            "auto_os",
            "Automatic OS detection",
            if state.auto_os { "On" } else { "Off" }.into(),
            "System",
        ),
    ];
    for (id, label, i, (lo, hi)) in SLEEP {
        let secs = state.sleep[i];
        let min = secs / 60;
        let known = secs.is_multiple_of(60) && (lo..=hi).contains(&min);
        controls.push(
            Control::new(
                id,
                label,
                Kind::Slider {
                    value: if known { f32::from(min) } else { f32::NAN },
                    min: f32::from(lo),
                    max: f32::from(hi),
                    step: 1.0,
                    unit: "min".into(),
                },
            )
            .group("System"),
        );
    }
    for (id, label, i) in DEEP_SLEEP {
        let secs = state.sleep[i];
        let text = match secs {
            0 => "Never".into(),
            s if s.is_multiple_of(60) => format!("{} min", s / 60),
            s => format!("{s} s"),
        };
        controls.push(readout(id, label, text, "System"));
    }
    controls
}

/// Whether key layers 1 and 2 hold the same keymap, once both are loaded.
fn layers_same(stored: &Stored) -> Option<bool> {
    stored.layers[Layer::Base1.index()]
        .zip(stored.layers[Layer::Base2.index()])
        .map(|(a, b)| a == b)
}

/// One SET for a control change, from the last state read. `modes` holds the last state read
/// for each effect (the board keeps one per effect), indexed by mode number.
pub fn encode_change(
    state: &State,
    modes: &[Option<LedParam>],
    control: &str,
    value: &Value,
) -> io::Result<Report> {
    let bad = || {
        refusal(
            io::ErrorKind::InvalidInput,
            format!("{control}: {value:?} not valid"),
        )
    };
    let mut led = state.led;
    let mut options = state.options;
    match (control, value) {
        ("debounce", Value::Number(v)) if v.fract() == 0.0 && *v >= 0.0 => {
            return encode_debounce(*v as u8).ok_or_else(bad);
        }
        ("layer", Value::Index(i)) if *i < 2 => {
            return encode_layer(if *i == 0 { 0 } else { 4 }).ok_or_else(bad);
        }
        (id, Value::Number(min)) if SLEEP.iter().any(|(s, ..)| *s == id) => {
            let (_, _, i, (lo, hi)) = *SLEEP.iter().find(|(s, ..)| *s == id).expect("matched");
            if min.fract() != 0.0 || *min < f32::from(lo) || *min > f32::from(hi) {
                return Err(bad());
            }
            let mut secs = state.sleep;
            secs[i] = *min as u16 * 60;
            return encode_sleep(secs).ok_or_else(bad);
        }
        _ => {}
    }
    if let ("hall_preset", Value::Index(i)) = (control, value) {
        // 0x1D has no layer byte, but the switch settings live per layer (#65)
        layer_guard(state, "switch settings")?;
        return u8::try_from(*i)
            .ok()
            .and_then(encode_hall_preset)
            .ok_or_else(bad);
    }
    match (control, value) {
        ("effect", Value::Index(i)) => {
            let mode = EFFECTS.get(*i).ok_or_else(bad)?.0;
            let own = modes.get(usize::from(mode)).copied().flatten();
            led = match own {
                // the target effect's own settings, as last read
                Some(own) => own,
                // never read: keep brightness and speed, carry the colour only from an effect
                // that has one, and start with no direction option
                None => LedParam {
                    mode,
                    speed: if led.speed <= 4 { led.speed } else { 2 },
                    brightness: led.brightness,
                    flags: colour_index(&led).unwrap_or(RAINBOW) as u8,
                    rgb: if led.mode == 13 {
                        [0xFA, 0xFF, 0xFA]
                    } else {
                        led.rgb
                    },
                },
            };
            led.mode = mode;
            match mode {
                // the picture number (high nibble) from its own settings, else picture 1; the
                // vendor's fixed cyan, which the firmware ignores
                13 => {
                    let picture = if own.is_some() {
                        led.flags & 0xF0
                    } else {
                        0x00
                    };
                    (led.flags, led.rgb) = (picture, [0x00, 0xC8, 0xC8]);
                }
                3 => led.flags = (led.flags & 0xF0) | 7,
                _ => {}
            }
        }
        ("speed" | "colour" | "colour_mode", _)
            if NO_SPEED.contains(&led.mode) && control == "speed"
                || NO_COLOUR.contains(&led.mode) && control != "speed" =>
        {
            // greyed out on the page then, so the effect changed on the keyboard
            return Err(effect_changed(led.mode));
        }
        ("brightness", Value::Number(v)) if (0.0..=4.0).contains(v) => led.brightness = *v as u8,
        ("speed", Value::Number(v)) if (0.0..=4.0).contains(v) && v.fract() == 0.0 => {
            led.speed = 4 - *v as u8
        }
        ("direction", Value::Index(i)) if *i < direction_options(led.mode).len() => {
            // picture mode: the option nibble as the vendor sends it, with a zero low nibble
            let low = if led.mode == 13 { 0 } else { led.flags & 0x0F };
            led.flags = ((*i as u8) << 4) | low
        }
        ("colour_mode", Value::Index(i)) if *i < COLOUR_MODES.len() => {
            led.flags = (led.flags & 0xF0) | *i as u8
        }
        ("colour", Value::Color(rgb)) => {
            led.rgb = if *rgb == [0xFF; 3] {
                [0xFA, 0xFF, 0xFA]
            } else {
                *rgb
            }; // as the vendor sends white
            led.flags = (led.flags & 0xF0) | CUSTOM as u8;
        }
        ("backlight", Value::Bool(on)) => set_bit(&mut options[0], OPT_BACKLIGHT_OFF, !on),
        ("win_lock", Value::Bool(on)) => set_bit(&mut options[0], OPT_WIN_LOCK, *on),
        _ => return Err(bad()),
    }
    if options != state.options {
        // the options (0x06/0x86) are one set for both key layers, so they work on either
        // (verified live 2026-12-22, ak820_live_layer2_options)
        if options[0] & OPT_KEYBOARD_LOCK != 0 {
            return Err(refusal(
                io::ErrorKind::Unsupported,
                "the keyboard is locked, so its options can't be changed",
            ));
        }
        // read-modify-write of all three bytes keeps the bits this driver does not model
        return Ok(packet(
            op::SET_KBOPTION,
            &[0, options[0], options[1], options[2]],
        ));
    }
    encode_ledparam(&led).ok_or_else(bad)
}

/// The preset whose per-key values the per-key controls write (0x9D 3).
const CUSTOM_PRESET: u8 = 3;
/// Per-key switch controls: enabled in the Custom preset only, as in the vendor app.
const HALL_PER_KEY: &[&str] = &[
    "hall_mode",
    "hall_mt_time",
    "hall_dks_start",
    "hall_dks",
    "hall_actuation",
    "hall_release",
    "hall_rt_press",
    "hall_rt_release",
];

/// Controls written for key layer 0 only: the preset (0x1D has no layer byte; set on layer 0, it
/// was also read on layer 4, 2026-12-30, but it was never sent there) and what only the key modes
/// use (their rows are layer 1's). The other per-key values go to the active layer (#285); the
/// options are global.
const LAYER0_CONTROLS: &[&str] = &["hall_preset", "hall_mt_time", "hall_dks_start", "hall_dks"];

/// Refuses a layer-0 write while the keyboard is on another layer.
/// shortcut: these writes target layer 0 only; the preset can follow once 0x1D was tried on
/// layer 4.
pub fn layer_guard(state: &State, what: &str) -> io::Result<()> {
    if state.profile == 0 {
        return Ok(());
    }
    Err(refusal(
        io::ErrorKind::Unsupported,
        format!("{what} can be changed on Layer 1 only: pick it under \"Active key layer\" first"),
    ))
}

/// True for a debounce, sleep or layer value the board already has: nothing to send.
pub fn unchanged_setting(state: &State, control: &str, value: &Value) -> bool {
    match (control, value) {
        ("debounce", Value::Number(v)) => f32::from(state.debounce) == *v,
        ("layer", Value::Index(i)) => state.profile == if *i == 0 { 0 } else { 4 },
        (id, Value::Number(min)) => SLEEP
            .iter()
            .find(|(s, ..)| *s == id)
            .is_some_and(|(_, _, i, _)| f32::from(state.sleep[*i]) == min * 60.0),
        _ => false,
    }
}

/// True for a toggle set to the value it already has: nothing to send.
pub fn unchanged_toggle(state: &State, control: &str, value: &Value) -> bool {
    match (control, value) {
        ("backlight", Value::Bool(on)) => (state.options[0] & OPT_BACKLIGHT_OFF == 0) == *on,
        ("win_lock", Value::Bool(on)) => (state.options[0] & OPT_WIN_LOCK != 0) == *on,
        _ => false,
    }
}

/// True when a lighting frame would store exactly what the board last reported: nothing to
/// send (#101). White already reads back as the `FA FF FA` the encoder sends.
pub fn unchanged_ledparam(state: &State, report: &Report) -> bool {
    report[0] == op::SET_LEDPARAM && encode_ledparam(&state.led).is_some_and(|now| now == *report)
}

fn set_bit(byte: &mut u8, bit: u8, on: bool) {
    if on { *byte |= bit } else { *byte &= !bit }
}

/// Actuation and release travel in mm: the vendor's 0.1..4.0, capped at the default 3.7 mm
/// bottom dead zone as the vendor app caps it.
const TRAVEL: (f32, f32) = (0.1, 3.7);
/// The switch presets, by their byte.
const HALL_PRESETS: [&str; 4] = ["Comfort", "Sensitive", "Gaming", "Custom"];
/// Rapid-trigger steps in mm.
const RT_STEP: (f32, f32) = (0.2, 2.5);
/// The per-key modes offered, and their 0x1A byte 3 (#137). Toggle repeats or holds the key's
/// layer-1 action. Mod-tap holds the layer-1 action and taps the one in layer 1's tap layer.
/// DKS runs up to four actions (layers 0..3 at the key) on four travel stages each.
const HALL_MODES: [&str; 6] = [
    "Normal",
    "Rapid trigger",
    "Toggle (hold)",
    "Toggle (connect the dots)",
    "Mod-tap",
    "DKS",
];
const MODE_BYTES: [u8; 6] = [0x00, 0x80, 0x04, 0x05, MOD_TAP, DKS];
const MOD_TAP: u8 = 0x03;
/// The modes that bind or latch the key's action: refused on Fn keys and actions.
const ADVANCED: [u8; 4] = [0x04, 0x05, MOD_TAP, DKS];
const DKS: u8 = 0x02;
/// The DKS grid: rows are the four actions, columns the travel stages, cells the events.
const DKS_STAGES: [&str; 4] = [
    "Press past start",
    "Bottom out",
    "Release from bottom",
    "Release past start",
];
/// What a cell does from its stage on (see `dks_row_ok`).
const DKS_EVENTS: [&str; 4] = ["None", "Tap", "Hold to next", "Keep holding"];
/// The grid a key enters DKS with when its known grid is empty: action 1 (the key's own) held
/// from press past start until release past start, the vendor's widest bar (3, 3, 2, 0), so the
/// key types like a normal key until the grid is edited. Its last stage is 0 (no late hold).
/// The board's own grid can't be read on 1.13, and any DKS record replaces it anyway.
const DKS_SEED: [u8; 4] = [0x2F, 0, 0, 0];
/// The DKS start point in mm, the vendor's range.
const DKS_START: (f32, f32) = (0.5, 2.5);
/// The keys this app put in an `ADVANCED` mode, kept across runs: modes can't be read back on
/// 1.13, and the Fn guard must still know them after a restart. `slot=mode` (hex) once the
/// record has landed; `slot=mode?` from before the first SET of the change until then, so a
/// change that fails halfway still blocks Fn but proves nothing else. Cleared once a Normal or
/// rapid-trigger record has landed.
/// shortcut: a key with no mark counts as Normal, so a mode set by the vendor app (or before
/// this file existed) is invisible; there is no way to read it.
const KEY_MODES: &str = "key-modes.conf";
/// The section in `KEY_MODES`: the model, not the port, so a cable moved to another port keeps
/// its marks.
/// shortcut: two AK820 MAX boards share it per key (each save re-reads the file, so the last
/// write per key wins, and a factory reset clears both's); key it by a board id if anyone has two.
const KEY_MODES_ID: &str = "ajazz_ak820_max:3151:4015";

/// The section with each key's last landed switch record on the key layer `profile` (0x85), for
/// the marks' section `id`: one of its own, as 1.2.0 can't read the marks with anything else among
/// them.
fn values_id(id: &str, profile: u8) -> String {
    let layer = if profile == 0 { "" } else { "2" };
    format!("{id}/values{layer}")
}

/// A record as `KEY_MODES` keeps it: its fields in order, two hex digits each.
fn hall_text(k: &HallKey) -> String {
    let fields = [
        k.mode,
        k.actuation,
        k.release,
        k.rt_press,
        k.rt_release,
        k.mod_tap,
        k.dead_zone,
        k.dks_start,
    ];
    let bytes = fields.iter().chain(&k.dks_maps);
    bytes.map(|b| format!("{b:02x}")).collect()
}

/// The record in `text`, or `None` for one this app wouldn't send to the key on `profile`.
fn hall_from(profile: u8, slot: u8, text: &str) -> Option<HallKey> {
    let b: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    let [
        mode,
        actuation,
        release,
        rt_press,
        rt_release,
        mod_tap,
        dead_zone,
        dks_start,
        dks_maps @ ..,
    ] = <[u8; 12]>::try_from(b).ok()?;
    let key = HallKey {
        mode,
        actuation,
        release,
        rt_press,
        rt_release,
        mod_tap,
        dead_zone,
        dks_start,
        dks_maps,
    };
    let ok = MODE_BYTES.contains(&mode)
        && (1..=100).contains(&mod_tap)
        && (3..=23).contains(&dks_start)
        && self::dks_maps(&dks_cells(dks_maps)).is_some()
        && KEYS.iter().any(|k| k.led_index == slot);
    encode_hall_key(profile, slot, &key)
        .filter(|_| ok)
        .map(|_| key)
}

/// Each key's last landed record (`values_id`). One that can't be read or used is unknown.
fn load_values(id: &str, profile: u8) -> Vec<Option<HallKey>> {
    let mut values = vec![None; 128];
    let saved = crate::config::try_load_in(KEY_MODES, &values_id(id, profile)).unwrap_or_default();
    for (slot, text) in saved {
        if let Ok(slot @ 0..128) = slot.parse::<u8>() {
            values[usize::from(slot)] = hall_from(profile, slot, &text);
        }
    }
    values
}

/// One key's mark in `KEY_MODES`: its advanced mode (0 = none), and whether that record is
/// known to have landed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Mark {
    mode: u8,
    landed: bool,
}

/// The marks in `KEY_MODES` under `id`, per slot, or why they can't be read (the path and
/// cause, or the line it can't use).
fn read_marks(id: &str) -> Result<[Mark; 128], String> {
    let saved = crate::config::try_load_in(KEY_MODES, id).map_err(|e| e.to_string())?;
    let mut marks = [Mark::default(); 128];
    for (slot, mode) in saved {
        let bad = || format!("{KEY_MODES}: [{id}] {slot}={mode} isn't a key and its mode");
        let i: usize = slot
            .parse()
            .ok()
            .filter(|s| *s < marks.len())
            .ok_or_else(bad)?;
        let (code, landed) = match mode.strip_suffix('?') {
            Some(m) => (m, false),
            None => (mode.as_str(), true),
        };
        let code = u8::from_str_radix(code, 16)
            .ok()
            .filter(|m| ADVANCED.contains(m))
            .ok_or_else(bad)?;
        marks[i] = Mark { mode: code, landed };
    }
    Ok(marks)
}

/// `read_marks`, or `None` when the file exists but can't be read or holds something else:
/// then every key counts as maybe advanced.
fn load_marks(id: &str) -> Option<[Mark; 128]> {
    read_marks(id).ok()
}

/// The refusal while `KEY_MODES` can't be read, with why (`read_marks`).
fn unreadable_marks(id: &str) -> io::Error {
    let why = read_marks(id).err().unwrap_or_default();
    refusal(
        io::ErrorKind::Unsupported,
        format!(
            "the key-mode marks file can't be read ({why}), so any key may be in toggle, mod-tap \
             or DKS: fix it or restore {KEY_MODES}.bak (removing it forgets which keys are)"
        ),
    )
}

/// One key's Hall settings after a per-key control change, or `None` if the value is out of range.
pub fn hall_change(key: HallKey, control: &str, v: f32) -> Option<HallKey> {
    let tenths = (v * 10.0).round();
    let in_range = |(min, max): (f32, f32)| v >= min - 1e-4 && v <= max + 1e-4;
    let mut k = key;
    match control {
        "hall_mode" if v.fract() == 0.0 && v >= 0.0 && (v as usize) < HALL_MODES.len() => {
            k.mode = MODE_BYTES[v as usize];
            if k.mode == DKS && k.dks_maps == [0; 4] {
                // an empty grid types nothing; start from one that types like a normal key
                // shortcut: a grid kept from an earlier DKS comes back as it was,
                // even with action 1 all None (its rows were emptied on leaving); seed whenever
                // action 1 is empty if that ever confuses anyone
                k.dks_maps = DKS_SEED;
            }
        }
        // the vendor's 10..=1000 ms in 10 ms steps
        "hall_mt_time" if (10.0..=1000.0).contains(&v) && (v / 10.0).fract() == 0.0 => {
            k.mod_tap = (v / 10.0) as u8
        }
        "hall_actuation" if in_range(TRAVEL) => k.actuation = tenths as u8 - 1,
        "hall_release" if in_range(TRAVEL) => k.release = tenths as u8 - 1,
        "hall_rt_press" if in_range(RT_STEP) => k.rt_press = tenths as u8,
        "hall_rt_release" if in_range(RT_STEP) => k.rt_release = tenths as u8,
        "hall_dks_start" if in_range(DKS_START) => k.dks_start = tenths as u8 - 2,
        _ => return None,
    }
    Some(k)
}

/// One per-key switch change for the active key layer: the layer guard, the slot lookup (keys
/// only: the knob slots have no switch) and the `0x1A` record, from the settings written so far
/// on that layer (`hall`, see `Host::hall_on`).
pub fn encode_hall_change(
    state: &State,
    hall: &[Option<HallKey>],
    control: &str,
    slot: usize,
    v: f32,
) -> io::Result<(u8, HallKey, Report)> {
    let bad = || {
        refusal(
            io::ErrorKind::InvalidInput,
            format!("{control}: slot {slot}, {v} not valid"),
        )
    };
    if LAYER0_CONTROLS.contains(&control) {
        layer_guard(state, "switch settings")?;
    }
    if state.hall_preset != CUSTOM_PRESET {
        return Err(refusal(
            io::ErrorKind::Unsupported,
            "per-key switch values apply in the Custom preset only: choose Custom first",
        ));
    }
    let slot = KEYS
        .iter()
        .find(|k| usize::from(k.led_index) == slot)
        .ok_or_else(bad)?
        .led_index;
    let key = hall
        .get(usize::from(slot))
        .copied()
        .flatten()
        .unwrap_or(HALL_DEFAULT);
    if control == "hall_dks_start" && key.mode != DKS {
        return Err(refusal(
            io::ErrorKind::Unsupported,
            format!(
                "{} isn't in DKS mode: set its Key mode to DKS first",
                key_name(slot.into())
            ),
        ));
    }
    let key = hall_change(key, control, v).ok_or_else(bad)?;
    if [0, 65].contains(&slot) && key.mode & 0x7F != 0 {
        return Err(fn_keeps_normal());
    }
    if state.profile != 0 && key.mode & 0x7F != 0 {
        return Err(refusal(
            io::ErrorKind::Unsupported,
            "toggle, mod-tap and DKS are set on Layer 1 only",
        ));
    }
    let report = encode_hall_key(state.profile, slot, &key).ok_or_else(bad)?;
    Ok((slot, key, report))
}

/// The picture as the upload sends it, or `None` while any slot is unknown: unknown keys are
/// filled from the stored picture first, never sent as black.
pub fn picture_colors(picture: &[Option<Rgb>]) -> Option<[[u8; 3]; 128]> {
    let mut colors = [[0u8; 3]; 128];
    for (c, p) in colors.iter_mut().zip(picture) {
        *c = (*p)?;
    }
    (picture.len() == 128).then_some(colors)
}

/// Fills only the unknown slots of `picture` from the stored picture.
pub fn fill_unknown(picture: &mut [Option<Rgb>], stored: &[Rgb]) {
    for (p, s) in picture.iter_mut().zip(stored) {
        p.get_or_insert(*s);
    }
}

/// Whether two stored pictures have the same colour on every key (slots without one don't count).
fn same_keys(a: &[Rgb], b: &[Rgb]) -> bool {
    let color = |p: &[Rgb], slot: u8| p.get(usize::from(slot)).copied();
    KEYS.iter()
        .all(|k| color(a, k.led_index) == color(b, k.led_index))
}

/// The stored picture (`0x8C`, 6 raw pages, 128 × RGB). Faithful on this board only while
/// picture mode (13) is selected.
pub fn read_picture<T: Transport, C: Clock>(link: &mut Link<T, C>) -> io::Result<Vec<Rgb>> {
    let mut bytes = Vec::with_capacity(6 * REPORT_LEN);
    for page in 0..6 {
        bytes.extend_from_slice(&read_page(link, op::GET_USERPIC, 0, page)?);
    }
    Ok(bytes
        .chunks(3)
        .take(128)
        .map(|c| [c[0], c[1], c[2]])
        .collect())
}

// ---- Keymap and macros --------------------------------------------------------------------

/// The keymap layers this driver edits. Device layers 1–3 and 5–7 hold the DKS and mod-tap
/// bindings (#137); layers 1–3 (UI layer 1's taps and DKS actions) are edited, 5–7 were never
/// tried (`binding_ok`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// UI layer 1, device layer 0.
    Base1,
    /// UI layer 2, device layer 4.
    Base2,
    Fn,
    /// UI layer 1's mod-tap taps and DKS action 2, device layer 1 (auxiliary path only).
    Tap1,
    /// UI layer 1's DKS actions 3 and 4, device layers 2 and 3 (auxiliary path only).
    Dks3,
    Dks4,
}

impl Layer {
    /// Load order: the active layer first, then Fn, the second layer, then layer 1's mod-tap
    /// taps and DKS rows.
    pub const ALL: [Layer; 6] = [
        Layer::Base1,
        Layer::Fn,
        Layer::Base2,
        Layer::Tap1,
        Layer::Dks3,
        Layer::Dks4,
    ];
    /// The auxiliary layers of UI layer 1, as device layers 1, 2 and 3.
    const AUX: [Layer; 3] = [Layer::Tap1, Layer::Dks3, Layer::Dks4];

    fn index(self) -> usize {
        match self {
            Layer::Base1 => 0,
            Layer::Fn => 1,
            Layer::Base2 => 2,
            Layer::Tap1 => 3,
            Layer::Dks3 => 4,
            Layer::Dks4 => 5,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Layer::Base1 => "keymap_1",
            Layer::Base2 => "keymap_2",
            Layer::Fn => "keymap_fn",
            Layer::Tap1 => "keymap_1_tap",
            Layer::Dks3 => "keymap_1_dks3",
            Layer::Dks4 => "keymap_1_dks4",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Layer::Base1 => "Layer 1",
            Layer::Base2 => "Layer 2",
            Layer::Fn => "Fn layer",
            Layer::Tap1 => "Layer 1 taps (mod-tap), DKS action 2",
            Layer::Dks3 => "Layer 1 DKS action 3",
            Layer::Dks4 => "Layer 1 DKS action 4",
        }
    }

    fn from_id(id: &str) -> Option<Layer> {
        Layer::ALL.into_iter().find(|l| l.id() == id)
    }

    /// The read opcode and its first parameter (layer, or the Fn-layer index 0).
    fn read(self) -> (u8, u8) {
        match self {
            Layer::Base1 => (op::GET_KEYMATRIX, 0),
            Layer::Base2 => (op::GET_KEYMATRIX, 4),
            Layer::Fn => (op::GET_FN, 0),
            Layer::Tap1 => (op::GET_KEYMATRIX, 1),
            Layer::Dks3 => (op::GET_KEYMATRIX, 2),
            Layer::Dks4 => (op::GET_KEYMATRIX, 3),
        }
    }

    /// The single-slot write for `slot`.
    fn write(self, slot: u8, action: [u8; 4]) -> Option<Report> {
        match self {
            Layer::Base1 => encode_key_slot(0, slot, action),
            Layer::Base2 => encode_key_slot(4, slot, action),
            Layer::Fn => encode_fn_slot(slot, action),
            Layer::Tap1 => encode_binding(1, slot, action),
            Layer::Dks3 => encode_binding(2, slot, action),
            Layer::Dks4 => encode_binding(3, slot, action),
        }
    }

    /// An auxiliary layer: written through `Link::write_binding`, never `Link::write`.
    fn aux(self) -> bool {
        Layer::AUX.contains(&self)
    }

    /// What the user is told when `write` or `write_ok` refuses an action.
    fn refusal(self) -> io::Error {
        let why = match self {
            Layer::Base1 | Layer::Base2 => {
                "Esc and Fn keep their own actions, and the knob can't be Fn or run a macro while held"
            }
            Layer::Fn => {
                "on the Fn layer, the Fn key and the knob's turns keep their actions, no key can \
                 be Fn, and the knob can't run a macro while held"
            }
            Layer::Tap1 => {
                "Esc, Fn and the knob take no extra actions, and an extra action can't be Fn; \
                 other keys need the Mod-tap or DKS key mode"
            }
            Layer::Dks3 | Layer::Dks4 => {
                "Esc, Fn and the knob take no extra actions, and an extra action can't be Fn; \
                 other keys need the DKS key mode"
            }
        };
        refusal(io::ErrorKind::Unsupported, why)
    }

    /// Checks a write for this layer against the path it will take.
    fn write_ok(self, report: &Report) -> io::Result<()> {
        if !self.aux() {
            return allowed(report, WRITES);
        }
        binding_ok(report).then_some(()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "not an allowed auxiliary binding",
            )
        })
    }
}

/// One Fn-layer slot: `15 00 slot … CK` with the action at bytes 8..12. Flash write.
pub fn encode_fn_slot(slot: u8, action: [u8; 4]) -> Option<Report> {
    if slot > 127 {
        return None;
    }
    let mut r = packet(op::SET_FN_SLOT, &[0, slot]);
    r[8..12].copy_from_slice(&action);
    Some(r)
}

/// The knob's three remappable slots: no LED, drawn above the nav column.
const KNOB: [(&str, f32, u8); 3] = [
    ("Knob ↺", 14.0, 91),
    ("Knob", 14.875, 53),
    ("Knob ↻", 15.625, 90),
];

/// The remappable keys in `KeyMap` order (the 81 keys, then the knob) and their slots.
pub fn keymap_keys() -> Vec<(Key, u8)> {
    let mut keys: Vec<(Key, u8)> = keys()
        .into_iter()
        .map(|k| {
            let slot = k.led_index as u8;
            (k, slot)
        })
        .collect();
    for (label, x, slot) in KNOB {
        keys.push((
            Key {
                label: label.into(),
                x,
                y: 0.0,
                w: 0.75,
                h: 1.0,
                led_index: usize::from(slot),
            },
            slot,
        ));
    }
    keys
}

/// Named actions with a fixed code. Positions 0 and 1 share the all-zero code: "Disabled" in a
/// base layer, "Base layer" (fall through) in the Fn layer. Key layers 1 and 2 show position 1 as
/// `OWN_FUNCTION`.
const NAMED: &[(&str, [u8; 4])] = &[
    ("Disabled", [0, 0, 0, 0]),
    ("Base layer", [0, 0, 0, 0]),
    ("Fn", [0x0A, 0x01, 0x00, 0x00]),
    ("Right Fn", [0x0A, 0x01, 0x01, 0x00]),
    ("Mouse left", [0x01, 0x00, 0xF0, 0x00]),
    ("Mouse right", [0x01, 0x00, 0xF1, 0x00]),
    ("Mouse middle", [0x01, 0x00, 0xF2, 0x00]),
    ("Mouse back", [0x01, 0x00, 0xF3, 0x00]),
    ("Mouse forward", [0x01, 0x00, 0xF4, 0x00]),
    ("Wheel up", [0x01, 0x00, 0xF5, 0x01]),
    ("Wheel down", [0x01, 0x00, 0xF5, 0xFF]),
    ("Power", [0x02, 0x81, 0x00, 0x00]),
    ("Sleep", [0x02, 0x82, 0x00, 0x00]),
    ("Wake", [0x02, 0x83, 0x00, 0x00]),
];
const DISABLED: usize = 0;
const BASE_LAYER: usize = 1;
/// `BASE_LAYER`'s name in key layers 1 and 2, which have nothing below them: `own_code`.
const OWN_FUNCTION: &str = "The key's own function";
/// What each key types by itself, as keyboard usages in the order of `KEYS`; 0 for Fn.
#[rustfmt::skip]
const OWN_USAGES: [u8; 81] = [
    0x29, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, // Esc, F1..F12
    0x35, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2E, 0x2A, 0x4C, // ` 1..0 ..Del
    0x2B, 0x14, 0x1A, 0x08, 0x15, 0x17, 0x1C, 0x18, 0x0C, 0x12, 0x13, 0x2F, 0x30, 0x31, 0x4B, // Tab Q..PgUp
    0x39, 0x04, 0x16, 0x07, 0x09, 0x0A, 0x0B, 0x0D, 0x0E, 0x0F, 0x33, 0x34, 0x28, 0x4E, // Caps A..PgDn
    0xE1, 0x1D, 0x1B, 0x06, 0x19, 0x05, 0x11, 0x10, 0x36, 0x37, 0x38, 0xE5, 0x52, 0x4D, // Shift Z..End
    0xE0, 0xE3, 0xE2, 0x2C, 0xE6, 0, 0xE4, 0x50, 0x51, 0x4F, // Ctrl..Right
];
/// What some of the board's own codes do, as Fn with their key showed: names to read only. Such a
/// code still goes back only to the key it came from (`Actions::unnamed`), so it's not in `NAMED`.
const SYSTEM: [(&str, [u8; 4]); 4] = [
    ("Factory reset (hold)", [0x0A, 0x02, 0x00, 0x00]),
    ("Win key lock", [0x0A, 0x03, 0x00, 0x00]),
    ("Backlight on/off", [0x0A, 0x09, 0x00, 0x00]),
    ("Screen: time or animation", [0x0A, 0x21, 0x00, 0x00]),
];
/// The firmware `FN_FACTORY` was read from.
const FN_FACTORY_REVISION: &str = "1.13";
/// The Fn layer's codes without an entry in `NAMED`, by slot, as the keyboard left the factory:
/// offered even when a key no longer holds its own, which only a factory reset would bring back.
const FN_FACTORY: [(u8, [u8; 4]); 23] = [
    (1, [0x0D, 0x06, 0x80, 0x00]),  // `
    (7, [0x0D, 0x06, 0x00, 0x00]),  // 1
    (8, [0x0E, 0x00, 0x00, 0x00]),  // Q
    (13, [0x0D, 0x06, 0x01, 0x00]), // 2
    (14, [0x0E, 0x00, 0x01, 0x00]), // W
    (17, [0x0A, 0x03, 0x00, 0x00]), // Win
    (19, [0x0D, 0x06, 0x02, 0x00]), // 3
    (20, [0x0E, 0x00, 0x02, 0x00]), // E
    (22, [0x0A, 0x09, 0x00, 0x00]), // X
    (26, [0x0E, 0x00, 0x05, 0x00]), // R
    (28, [0x0A, 0x19, 0x00, 0x00]), // C
    (34, [0x0A, 0x20, 0x00, 0x00]), // V
    (40, [0x0A, 0x21, 0x00, 0x00]), // B
    (41, [0x0A, 0x02, 0x00, 0x00]), // Space
    (46, [0x0A, 0x22, 0x00, 0x00]), // N
    (67, [0x0D, 0x03, 0x01, 0x00]), // -
    (73, [0x0D, 0x03, 0x02, 0x00]), // =
    (77, [0x0D, 0x05, 0x00, 0x00]), // Left
    (79, [0x0A, 0x08, 0x00, 0x00]), // Backspace
    (80, [0x0D, 0x01, 0x00, 0x00]), // \
    (82, [0x0D, 0x02, 0x01, 0x00]), // Up
    (83, [0x0D, 0x02, 0x02, 0x00]), // Down
    (89, [0x0D, 0x05, 0x01, 0x00]), // Right
];
/// Macro binding modes, `09 mode slot 00`.
const MACRO_MODES: [&str; 3] = ["repeat", "toggle", "while held"];
const MACRO_OPTIONS: usize = MACRO_SLOTS as usize * MACRO_MODES.len();

/// The keymap action list shared by the three layers: `NAMED`, then the macro bindings, then
/// every code read from the board that has no name. Append-only for the device's lifetime,
/// because `Action::Named` is a position.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Actions {
    /// Codes without a name, with the layer slots they were read from. One may only be
    /// written back where it came from: several are system functions (Fn+Space factory
    /// reset when held, connection select) that mustn't land on other keys.
    unnamed: Vec<([u8; 4], Vec<Source>)>,
}

/// The code with which a key of key layers 1 and 2 does what it does by itself, as the keyboard
/// left the factory (both layers of the backup from before the first write).
fn own_code(slot: u8) -> Option<[u8; 4]> {
    Some(match slot {
        65 => [0x0A, 0x01, 0x00, 0x00], // Fn
        53 => [0x03, 0x00, 0xE2, 0x00], // the knob: mute, volume up and down
        90 => [0x03, 0x00, 0xE9, 0x00],
        91 => [0x03, 0x00, 0xEA, 0x00],
        _ => {
            let i = KEYS.iter().position(|k| k.led_index == slot)?;
            [0, 0, OWN_USAGES[i], 0]
        }
    })
}

/// Where a code was read: its layer and slot.
type Source = (Layer, u8);

impl Actions {
    /// The options as `layer`'s map lists them: the same ones in the same order everywhere. What
    /// `encode` always refuses in `layer` has no name there, so the list leaves it out (#1059), and
    /// a search for a key finds its Fn function only on the Fn layer (#781).
    pub fn options(&self, layer: Layer) -> Vec<String> {
        let mut options: Vec<String> = NAMED.iter().map(|(n, _)| n.to_string()).collect();
        match layer {
            Layer::Base1 | Layer::Base2 => options[BASE_LAYER] = OWN_FUNCTION.into(),
            Layer::Fn => options[DISABLED].clear(),
            Layer::Tap1 | Layer::Dks3 | Layer::Dks4 => options[BASE_LAYER].clear(),
        }
        for slot in 0..MACRO_SLOTS {
            for mode in MACRO_MODES {
                options.push(format!("Macro {} ({mode})", slot + 1));
            }
        }
        for (c, from) in &self.unnamed {
            // refused where it wasn't read from
            if !from.iter().any(|(l, _)| *l == layer) {
                options.push(String::new());
                continue;
            }
            let known = SYSTEM.iter().find(|(_, code)| code == c);
            let code = format!("{:02X} {:02X} {:02X} {:02X}", c[0], c[1], c[2], c[3]);
            // what it does isn't known: named by the one key it belongs to
            let key = match from[..] {
                [(Layer::Fn, slot)] => key_label(slot.into()),
                _ => None,
            };
            options.push(match (known, key) {
                (Some((name, _)), _) => name.to_string(),
                (None, Some((side, key))) => format!("Fn + {side}{key} function ({code})"),
                (None, None) => format!("System {code}"),
            });
        }
        options
    }

    /// The action for a slot's code; a code without a name is appended as an option, and
    /// the slot it came from is recorded.
    pub fn decode(&mut self, code: [u8; 4], layer: Layer, slot: u8) -> Action {
        if code == [0; 4] {
            return Action::Named(if layer == Layer::Fn {
                BASE_LAYER
            } else {
                DISABLED
            });
        }
        let key = |b: u8| (0x04..=0xE7).contains(&b);
        let page7 =
            |bs: &[u8]| Action::Keys(bs.iter().map(|b| 0x0007_0000 | u32::from(*b)).collect());
        match code {
            // only the layouts the vendor writes, so a re-encode gives the same bytes
            [0, 0, k, 0] if key(k) => return page7(&[k]),
            [0, m, k, 0] if key(m) && key(k) => return page7(&[m, k]),
            [0, m1, m2, k] if key(m1) && key(m2) && key(k) => return page7(&[m1, m2, k]),
            [0x03, 0, lo, hi] if (lo, hi) != (0, 0) => {
                return Action::Keys(vec![0x000C_0000 | u32::from(u16::from_le_bytes([lo, hi]))]);
            }
            [0x09, mode, slot, 0]
                if usize::from(mode) < MACRO_MODES.len() && slot < MACRO_SLOTS =>
            {
                return Action::Named(
                    NAMED.len() + usize::from(slot) * MACRO_MODES.len() + usize::from(mode),
                );
            }
            _ => {}
        }
        if let Some(i) = NAMED.iter().skip(2).position(|(_, c)| *c == code) {
            return Action::Named(i + 2);
        }
        let i = self
            .unnamed
            .iter()
            .position(|(c, _)| *c == code)
            .unwrap_or_else(|| {
                self.unnamed.push((code, Vec::new()));
                self.unnamed.len() - 1
            });
        if !self.unnamed[i].1.contains(&(layer, slot)) {
            self.unnamed[i].1.push((layer, slot));
        }
        Action::Named(NAMED.len() + MACRO_OPTIONS + i)
    }

    /// The code for an action in `layer` at `slot`, or `InvalidInput` for one this keyboard
    /// can't store there.
    pub fn encode(&self, action: &Action, layer: Layer, slot: u8) -> io::Result<[u8; 4]> {
        let bad = |why: &str| refusal(io::ErrorKind::InvalidInput, why);
        match action {
            Action::Named(DISABLED) if layer == Layer::Fn => Err(bad(
                "a key can't be disabled on the Fn layer; \"Base layer\" lets it do what it does \
                 without Fn",
            )),
            Action::Named(BASE_LAYER) if matches!(layer, Layer::Base1 | Layer::Base2) => {
                own_code(slot).ok_or_else(|| bad("no such key"))
            }
            Action::Named(BASE_LAYER) if layer != Layer::Fn => {
                Err(bad("\"Base layer\" works on the Fn layer only"))
            }
            Action::Named(n) if *n < NAMED.len() => Ok(NAMED[*n].1),
            Action::Named(n) if *n < NAMED.len() + MACRO_OPTIONS => {
                let i = n - NAMED.len();
                Ok([
                    0x09,
                    (i % MACRO_MODES.len()) as u8,
                    (i / MACRO_MODES.len()) as u8,
                    0,
                ])
            }
            Action::Named(n) => {
                let (code, from) = self
                    .unnamed
                    .get(n - NAMED.len() - MACRO_OPTIONS)
                    .ok_or_else(|| bad("no such option"))?;
                if from.contains(&(layer, slot)) {
                    Ok(*code)
                } else {
                    Err(bad(
                        "this action can only go back to the key it came from; keys and media \
                         keys are under \"A key combination\"",
                    ))
                }
            }
            Action::Keys(usages) => {
                let ids: Option<Vec<u8>> = usages
                    .iter()
                    .map(|u| {
                        (u >> 16 == 0x07 && (0x04..=0xE7).contains(&(u & 0xFFFF)))
                            .then_some((u & 0xFF) as u8)
                    })
                    .collect();
                match (ids.as_deref(), usages.as_slice()) {
                    (Some([k]), _) => Ok([0, 0, *k, 0]),
                    (Some([m, k]), _) => Ok([0, *m, *k, 0]),
                    (Some([m1, m2, k]), _) => Ok([0, *m1, *m2, *k]),
                    (_, [u]) if u >> 16 == 0x0C && u & 0xFFFF != 0 => {
                        let [lo, hi] = ((u & 0xFFFF) as u16).to_le_bytes();
                        Ok([0x03, 0, lo, hi])
                    }
                    _ => Err(bad("up to 3 keyboard keys together, or one media key")),
                }
            }
        }
    }
}

/// Encoded macro: u16 LE repeat count, then records, then `00 00 00 00`. Keys and buttons are
/// `code flags` (bit 7 down, bits 0..6 an inline delay of 1..127 ms, else a u16 delay follows),
/// a move is `F9 flags dx dy` (plus a u16 delay when flags is 0), a lone delay `00 00 lo hi`.
/// Zero delays are dropped: a zero lone delay would read as the end.
pub fn encode_macro_steps(repeat: u16, steps: &[Step]) -> io::Result<Vec<u8>> {
    let bad = |why: String| refusal(io::ErrorKind::InvalidInput, why);
    let lone = |out: &mut Vec<u8>, mut ms: u32| {
        while ms > 0 {
            let d = ms.min(0xFFFF) as u16;
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&d.to_le_bytes());
            ms -= u32::from(d);
        }
    };
    let mut out = repeat.to_le_bytes().to_vec();
    let mut i = 0;
    // delays before the first event
    while let Some(Step::Delay(ms)) = steps.get(i) {
        lone(&mut out, *ms);
        i += 1;
    }
    while i < steps.len() {
        let (code, down, mv) = match steps[i] {
            Step::Key { usage, down }
                if usage >> 16 == 0x07 && (0x04..=0xE7).contains(&(usage & 0xFFFF)) =>
            {
                ((usage & 0xFF) as u8, down, None)
            }
            Step::Button { button, down } if (1..=5).contains(&button) => {
                (0xF0 + button - 1, down, None)
            }
            Step::Move { dx, dy } => {
                let (Ok(dx), Ok(dy)) = (i8::try_from(dx), i8::try_from(dy)) else {
                    return Err(bad(format!("a move of ({dx}, {dy}) is beyond ±127")));
                };
                (0xF9, false, Some((dx, dy)))
            }
            s => {
                return Err(bad(format!(
                    "{s:?} can't be stored in this keyboard's macros"
                )));
            }
        };
        i += 1;
        let mut delay: u32 = 0;
        while let Some(Step::Delay(ms)) = steps.get(i) {
            delay = delay.saturating_add(*ms);
            i += 1;
        }
        let inline = if (1..=127).contains(&delay) {
            delay as u8
        } else {
            0
        };
        match mv {
            Some((dx, dy)) => out.extend_from_slice(&[0xF9, inline, dx as u8, dy as u8]),
            None => out.extend_from_slice(&[code, u8::from(down) << 7 | inline]),
        }
        if inline == 0 {
            let first = delay.min(0xFFFF) as u16;
            out.extend_from_slice(&first.to_le_bytes());
            lone(&mut out, delay - u32::from(first));
        }
    }
    out.extend_from_slice(&[0, 0, 0, 0]);
    Ok(out)
}

/// The repeat count and steps of a macro blob, or `None` for bytes this driver can't read.
pub fn decode_macro_steps(blob: &[u8]) -> Option<(u16, Vec<Step>)> {
    let repeat = u16::from_le_bytes([*blob.first()?, *blob.get(1)?]);
    let mut steps = Vec::new();
    let mut i = 2;
    let u16_at = |i: usize| Some(u16::from_le_bytes([*blob.get(i)?, *blob.get(i + 1)?]));
    let delay = |steps: &mut Vec<Step>, inline: u8, i: &mut usize| -> Option<()> {
        let ms = if inline > 0 {
            u32::from(inline)
        } else {
            let d = u16_at(*i)?;
            *i += 2;
            u32::from(d)
        };
        if ms > 0 {
            steps.push(Step::Delay(ms));
        }
        Some(())
    };
    loop {
        let code = *blob.get(i)?;
        match code {
            0 if blob.get(i..i + 4)? == [0, 0, 0, 0] => return Some((repeat, steps)),
            0 if *blob.get(i + 1)? == 0 => {
                steps.push(Step::Delay(u32::from(u16_at(i + 2)?)));
                i += 4;
            }
            0x04..=0xE7 | 0xF0..=0xF4 => {
                let flags = *blob.get(i + 1)?;
                let down = flags & 0x80 != 0;
                steps.push(if code >= 0xF0 {
                    Step::Button {
                        button: code - 0xF0 + 1,
                        down,
                    }
                } else {
                    Step::Key {
                        usage: 0x0007_0000 | u32::from(code),
                        down,
                    }
                });
                i += 2;
                delay(&mut steps, flags & 0x7F, &mut i)?;
            }
            0xF9 => {
                let flags = *blob.get(i + 1)?;
                let (dx, dy) = (*blob.get(i + 2)? as i8, *blob.get(i + 3)? as i8);
                steps.push(Step::Move {
                    dx: dx.into(),
                    dy: dy.into(),
                });
                i += 4;
                delay(&mut steps, flags & 0x7F, &mut i)?;
            }
            _ => return None,
        }
    }
}

/// Whether two blobs play the same. Bytes past the end marker don't count: they are left over
/// from longer macros, or the firmware's own (126 and 127).
fn same_macro(a: &[u8], b: &[u8]) -> bool {
    match (decode_macro_steps(a), decode_macro_steps(b)) {
        (None, None) => a == b,
        (a, b) => a == b,
    }
}

fn macro_is_empty(blob: &[u8]) -> bool {
    decode_macro_steps(blob).is_some_and(|(_, steps)| steps.is_empty())
}

/// The encoder's byte count, for the model's size checks (unencodable steps count as too big).
fn macro_size(steps: &[Step]) -> usize {
    encode_macro_steps(1, steps).map_or(usize::MAX, |b| b.len())
}

/// The vendor app treats a macro of 248 or more bytes as full.
pub const MACRO_MAX_BYTES: usize = 248;

/// Keymaps and macros as read from the board, filled a little at a time.
#[derive(Debug, Clone, Default)]
pub struct Stored {
    /// By `Layer::index`.
    pub layers: [Option<Keymap>; 6],
    /// Each layer as this driver's last verified write on this link left it.
    left: [Option<Keymap>; 6],
    /// A layer our own write un-loaded: as it was before, and the slot written.
    unsure: [Option<(Keymap, u8)>; 6],
    /// Raw 256-byte blobs by slot (`None` = not read yet).
    pub macros: Vec<Option<Vec<u8>>>,
}

impl Stored {
    fn new() -> Self {
        Self {
            layers: [None; 6],
            left: [None; 6],
            unsure: [None; 6],
            macros: vec![None; usize::from(MACRO_SLOTS)],
        }
    }

    /// Drops a layer something else changed, to be loaded again in idle time (`background`).
    fn changed(&mut self, layer: Layer) -> io::Error {
        self.layers[layer.index()] = None;
        self.unsure[layer.index()] = None;
        refusal(
            io::ErrorKind::Other,
            format!("{} changed on the keyboard; reloading", layer.label()),
        )
    }

    fn loaded(&self) -> (usize, usize) {
        (
            self.layers.iter().flatten().count(),
            self.macros.iter().flatten().count(),
        )
    }

    /// Whether any loaded layer binds macro `slot`.
    fn bound(&self, slot: u8) -> bool {
        self.layers
            .iter()
            .flatten()
            .flatten()
            .any(|c| c[0] == 0x09 && c[2] == slot && c[3] == 0)
    }
}

/// Raw pages after one 0x80 sentinel, each read twice; a page that differs between its reads
/// or equals the sentinel or its own request is refused.
fn read_pages<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    opcode: u8,
    a: u8,
    pages: std::ops::Range<u8>,
) -> io::Result<Vec<Report>> {
    let pages = read_pages_until(link, opcode, a, pages, &|| false)?;
    Ok(pages.expect("never stopped"))
}

/// `read_pages`, checking `stop()` before each transfer: `None` once it's true, the pages read
/// so far dropped.
fn read_pages_until<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    opcode: u8,
    a: u8,
    pages: std::ops::Range<u8>,
    stop: &dyn Fn() -> bool,
) -> io::Result<Option<Vec<Report>>> {
    if stop() {
        return Ok(None);
    }
    let sentinel = link.query(&packet(op::GET_REV, &[]))?;
    let mut out = Vec::new();
    for page in pages {
        let request = packet(opcode, &[a, page]);
        let mut reads = [[0; REPORT_LEN]; 2];
        for read in &mut reads {
            if stop() {
                return Ok(None);
            }
            *read = link.query(&request)?;
        }
        let [reply, again] = reads;
        if reply != again || reply == sentinel || reply == request {
            return Err(io::Error::other(format!(
                "no reply to {opcode:#04x} {a} {page}"
            )));
        }
        out.push(reply);
    }
    Ok(Some(out))
}

/// A macro slot's blob: page 0, and pages 1..=3 only when page 0 isn't empty. `None` when
/// `stop()` cut it short.
fn read_macro<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    slot: u8,
    stop: &dyn Fn() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    let Some(first) = read_pages_until(link, op::GET_MACRO, slot, 0..1, stop)? else {
        return Ok(None);
    };
    let mut blob: Vec<u8> = first[0].to_vec();
    if blob.iter().any(|b| *b != 0) {
        let Some(rest) = read_pages_until(link, op::GET_MACRO, slot, 1..4, stop)? else {
            return Ok(None);
        };
        for page in rest {
            blob.extend_from_slice(&page);
        }
    }
    blob.resize(MACRO_BYTES, 0);
    Ok(Some(blob))
}

/// Loads the next layer or macro not loaded yet, in order (layer 1, Fn, layer 2, the
/// auxiliary layers, then the macros). `false` when nothing is left, or when `stop()` cut it
/// short: the half-read unit is dropped, to be read again whole.
pub fn load_next<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    stored: &mut Stored,
    stop: &dyn Fn() -> bool,
) -> io::Result<bool> {
    if let Some(layer) = Layer::ALL
        .into_iter()
        .find(|l| stored.layers[l.index()].is_none())
    {
        let (opcode, a) = layer.read();
        let Some(pages) = read_pages_until(link, opcode, a, 0..KEYMAP_PAGES, stop)? else {
            return Ok(false);
        };
        // an error, not a skip, so a layer that never decodes isn't read again forever
        let map = decode_keymap(&pages).ok_or_else(|| io::Error::other("a short layer"))?;
        stored.layers[layer.index()] = Some(map);
        return Ok(true);
    }
    let Some(slot) = (0..MACRO_SLOTS).find(|s| stored.macros[usize::from(*s)].is_none()) else {
        return Ok(false);
    };
    let Some(blob) = read_macro(link, slot, stop)? else {
        return Ok(false);
    };
    stored.macros[usize::from(slot)] = Some(blob);
    Ok(true)
}

/// Every layer and macro as the board has them now, about 40 s.
fn load_all<T: Transport, C: Clock>(link: &mut Link<T, C>) -> io::Result<Stored> {
    let mut stored = Stored::new();
    while load_next(link, &mut stored, &|| false)? {}
    Ok(stored)
}

/// Device layers 5..7, which the page doesn't show.
fn read_extra<T: Transport, C: Clock>(link: &mut Link<T, C>) -> io::Result<[Keymap; 3]> {
    let mut extra = [[[0; 4]; 128]; 3];
    for (i, m) in (5u8..).zip(extra.iter_mut()) {
        let pages = read_pages(link, op::GET_KEYMATRIX, i, 0..KEYMAP_PAGES)?;
        *m = decode_keymap(&pages).ok_or_else(|| io::Error::other("a short layer"))?;
    }
    Ok(extra)
}

/// Why a factory reset stops when `what` read differently than before.
fn backup_unsure(what: &str) -> io::Error {
    refusal(
        io::ErrorKind::Other,
        format!(
            "{what} read differently than before, so no reset was sent: close other programs \
             that use the keyboard, then try again"
        ),
    )
}

/// The slot's page, read now. Refused if it isn't as loaded.
fn read_unchanged<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    stored: &mut Stored,
    layer: Layer,
    slot: u8,
) -> io::Result<Report> {
    let map = stored.layers[layer.index()].ok_or_else(|| not_loaded(layer, None))?;
    let (opcode, a) = layer.read();
    let page = slot / 16;
    let fresh = read_page(link, opcode, a, page)?;
    let cached = map[usize::from(page) * 16..usize::from(page) * 16 + 16].as_flattened();
    if fresh[..] != *cached {
        return Err(stored.changed(layer));
    }
    Ok(fresh)
}

/// `why` the loading stopped, if it did.
fn not_loaded(layer: Layer, why: Option<&str>) -> io::Error {
    match why {
        // the read that failed is the reason, so not a refusal
        Some(why) => io::Error::other(format!(
            "{} isn't loaded. Loading stopped: {why}; it's tried again now",
            layer.label()
        )),
        None => refusal(
            io::ErrorKind::Other,
            "Key layers are still loading: try again when \"Keymap and macros\" shows 6 of 6 \
             layers",
        ),
    }
}

/// Writes one keymap slot: re-reads its page first (refusing if the board changed since it was
/// loaded), writes, then re-reads the page and fills `stored` from that read only, failing if
/// the slot doesn't hold the new code. A write the firmware drops is an error, never a success.
/// `before_set` is called once every check has passed, just before the SET.
pub fn write_key_slot_then<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    stored: &mut Stored,
    layer: Layer,
    slot: u8,
    code: [u8; 4],
    before_set: impl FnOnce(),
) -> io::Result<()> {
    let map = stored.layers[layer.index()].ok_or_else(|| not_loaded(layer, None))?;
    let report = layer
        .write(slot, code)
        .ok_or_else(|| refusal(io::ErrorKind::InvalidInput, "bad slot"))?;
    layer.write_ok(&report)?; // before the pre-read, so a refused write changes nothing
    let (opcode, a) = layer.read();
    let page = slot / 16;
    let fresh = read_unchanged(link, stored, layer, slot)?;
    // unknown from here until a read-back succeeds: a failed one must not leave the old
    // value looking current
    stored.layers[layer.index()] = None;
    stored.unsure[layer.index()] = Some((map, slot));
    before_set();
    if layer.aux() {
        link.write_binding(&report)?;
    } else {
        link.write(&report)?;
    }
    let after = read_page(link, opcode, a, page)?;
    let mut map = map;
    for (i, c) in after.chunks(4).enumerate() {
        map[usize::from(page) * 16 + i] = [c[0], c[1], c[2], c[3]];
    }
    let moved = (0..16)
        .any(|i| i != usize::from(slot % 16) && after[i * 4..i * 4 + 4] != fresh[i * 4..i * 4 + 4]);
    if moved {
        // the page hasn't shown those, so the batch's next key mustn't replace one
        let e = stored.changed(layer);
        return Err(after_write(e));
    }
    stored.layers[layer.index()] = Some(map);
    let landed = map[usize::from(slot)];
    if landed != code {
        // the kind a restore names and goes on after, as for a macro
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} didn't keep its new action on \"{}\"; the key map shows what it has now. \
                 Try again",
                key_name(slot.into()),
                layer.label()
            ),
        ));
    }
    Ok(())
}

/// Writes one macro slot, then reads it back and fills `stored` from that read, failing unless
/// it decodes to the same repeat count and steps. Every page the encoding covers is sent, the
/// end marker included; pages past it keep their old bytes, so only the part up to the end
/// marker counts. Blob bytes 126 and 127 are written by the firmware itself (seen live, #67),
/// though not in a macro that reaches past them (166 bytes read back whole, 2026-12-30).
pub fn write_macro<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    stored: &mut Stored,
    slot: u8,
    repeat: u16,
    steps: &[Step],
) -> io::Result<()> {
    // a repeat count of 0 has unknown firmware behaviour: write 1
    let blob = encode_macro_steps(repeat.max(1), steps)?;
    if blob.len() > MACRO_MAX_BYTES {
        return Err(refusal(
            io::ErrorKind::InvalidInput,
            format!("{} bytes, the limit is {MACRO_MAX_BYTES}", blob.len()),
        ));
    }
    let want = decode_macro_steps(&blob).expect("own encoding decodes");
    let pages = encode_macro(slot, &blob)
        .ok_or_else(|| refusal(io::ErrorKind::InvalidInput, "bad macro slot"))?;
    stored.macros[usize::from(slot)] = None; // unknown until the read-back succeeds
    for page in &pages {
        link.write(page)?;
    }
    let mut after = Vec::with_capacity(MACRO_BYTES);
    for page in 0..4 {
        after.extend_from_slice(&read_page(link, op::GET_MACRO, slot, page)?);
    }
    let got = decode_macro_steps(&after);
    stored.macros[usize::from(slot)] = Some(after);
    if got.as_ref() != Some(&want) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "macro {} wasn't stored as it was sent; check its steps, then save it again",
                slot + 1
            ),
        ));
    }
    Ok(())
}

/// Why a key layer that isn't loaded is off.
const LOADING: &str = "key layers are still loading";

/// The `KeyMap` controls (one per layer) and the `Macros` control, from what's loaded so far.
pub fn keymap_controls(stored: &Stored, actions: &mut Actions) -> Vec<Control> {
    let keys = keymap_keys();
    let mut controls: Vec<Control> = Vec::new();
    let mut decoded = Vec::new();
    // a change would replace actions the page hasn't shown (#469)
    let off = |layer: Layer| stored.layers[layer.index()].is_none().then_some(LOADING);
    for layer in [
        Layer::Base1,
        Layer::Base2,
        Layer::Fn,
        Layer::Tap1,
        Layer::Dks3,
        Layer::Dks4,
    ]
    .into_iter()
    {
        let acts: Vec<Option<Action>> = match &stored.layers[layer.index()] {
            Some(map) => keys
                .iter()
                .map(|(_, slot)| Some(actions.decode(map[usize::from(*slot)], layer, *slot)))
                .collect(),
            None => vec![None; keys.len()],
        };
        decoded.push((layer, acts));
    }
    // after all the decoding, so new unnamed codes are in every list
    for (layer, acts) in decoded {
        let help = match layer {
            Layer::Tap1 => "Used by mod-tap and DKS keys only. Disabled means no extra action.",
            Layer::Dks3 | Layer::Dks4 => "Used by DKS keys only. Disabled means no extra action.",
            Layer::Base1 => "\"The key's own function\" puts a key back, here and on Layer 2.",
            Layer::Base2 => "",
            Layer::Fn => {
                "What a key does while you hold Fn. \"Base layer\" lets it do the same as without Fn."
            }
        };
        controls.push(
            Control::new(
                layer.id(),
                layer.label(),
                Kind::KeyMap {
                    keys: keys.iter().map(|(k, _)| k.clone()).collect(),
                    actions: acts,
                    options: actions.options(layer),
                    max_keys: 3,
                },
            )
            .group("Keymap")
            .help(help)
            .unavailable(off(layer)),
        );
    }
    // before the macros, so that the page has one "Keymap" heading
    let (layers, macros) = stored.loaded();
    let total = Layer::ALL.len();
    let state = if layers == total && macros == usize::from(MACRO_SLOTS) {
        "Loaded".to_string()
    } else {
        format!("Loading: {layers} of {total} layers, {macros} of {MACRO_SLOTS} macros")
    };
    controls.push(
        Control::new("keymap_state", "Keymap and macros", Kind::Readout(state)).group("Keymap"),
    );
    let macros = (0..MACRO_SLOTS)
        .map(|slot| {
            let read = stored.macros[usize::from(slot)]
                .as_deref()
                .and_then(decode_macro_steps);
            Macro {
                name: format!("Macro {}", slot + 1),
                // an empty slot reads repeat 0; offer 1 for a new macro there
                repeat: Some(
                    read.as_ref()
                        .map_or(1, |(r, s)| if s.is_empty() && *r == 0 { 1 } else { *r }),
                ),
                steps: read.map(|(_, s)| s),
                bound: stored.bound(slot),
            }
        })
        .collect();
    controls.push(
        Control::new(
            "macros",
            "Macros",
            Kind::Macros {
                macros,
                steps: vec![
                    StepKind::Key,
                    StepKind::Button,
                    StepKind::Delay,
                    StepKind::Move,
                ],
                buttons: 5,
                max_bytes: MACRO_MAX_BYTES,
                max_total: usize::from(MACRO_SLOTS) * MACRO_MAX_BYTES,
                keeps_unread: false, // a second save replaces it, with a backup
                keeps_bound: false,
                size: MacroSize(macro_size),
            },
        )
        .group("Macros")
        .help(
            "To use a saved macro, put it on a key under Keymap: \"repeat\" plays it as often as \
             \"Repeat\" says, \"toggle\" starts and stops it with a press each, \"while held\" plays it \
             as long as you hold the key.\n\
             Mouse buttons: 1 is left, 2 right, 3 middle, 4 back and 5 forward. A key or button \
             that is pressed needs a release after it. A pause of 1 to 127 ms takes less room \
             than no pause.",
        ),
    );
    controls
}

/// The vendor interface: `0xFFFF:2`, no report id, 64-byte feature report. Interfaces 0 and 1
/// carry the keystrokes and are never opened. Wired only: a Bluetooth node has no USB interface
/// number, and the board refuses screen uploads over Bluetooth and 2.4 GHz.
fn is_vendor_node(interface: Option<u8>, descriptor: &[u8]) -> bool {
    interface == Some(2) && descriptor.starts_with(&[0x06, 0xFF, 0xFF, 0x09, 0x02])
}

/// The factory reset and its restore (#183). The reset waits for a full keymap and macro load,
/// as its backup needs them; the restore for a backup and a full load after the reset.
fn reset_controls(
    loaded: bool,
    latest: Option<&std::path::Path>,
    note: &str,
    left: &str,
) -> Vec<Control> {
    let group = "Factory reset";
    let readout =
        |id, label, text: String| Control::new(id, label, Kind::Readout(text)).group(group);
    let action = |id, label, enabled| Control {
        enabled,
        ..Control::new(id, label, Kind::Action).group(group)
    };
    let backup = latest.and_then(reset_secs);
    let unrestored = latest.is_some_and(|p| !p.join(RESTORED).exists());
    let mut v = vec![
        readout(
            "reset_lost",
            "Lost for good",
            "Pairings, switch values, key modes and their extra actions, other per-key pictures and effect colours".into(),
        ),
        action("factory_reset", "Factory reset", loaded && !unrestored).confirm(
            // no longer than this: at a 29 px font it already scrolls in the smallest window
            "This erases the keyboard's Bluetooth and 2.4 GHz pairings, and it can't be undone. \
             Keymaps, macros, settings and the current lighting are backed up first, for \
             \"Restore from backup\". That takes about a minute, and closing RGB GUI doesn't stop \
             the reset. Not restored: key modes and their extra actions (tap, DKS actions 2 to 4), \
             Custom preset switch values, other effects' colours and per-key pictures not shown now. The report rate and OS detection may be \
             reset, and aren't restored. The screen's pictures probably stay, the animation \
             may not.",
        ),
        readout(
            "reset_backup",
            "Last backup",
            match (backup, unrestored) {
                (None, _) => "None yet".into(),
                (Some(secs), false) => backup_time(secs),
                (Some(secs), true) => format!("{} (not restored)", backup_time(secs)),
            },
        ),
        action(
            "factory_restore",
            "Restore from backup",
            loaded && backup.is_some(),
        )
        .confirm(
            "The keymaps, macros, settings and lighting of the last backup replace what is on the \
             keyboard now. The keys, macros and per-key picture they replace are saved first, in \
             RGB GUI's backup folder. Reading the keyboard takes about a minute, then each change a \
             few seconds: leave it plugged in.",
        ),
    ];
    // whenever a button is greyed, a readout above both says why
    if !loaded {
        let why = "Waits until keymaps and macros have loaded".into();
        v.insert(1, readout("reset_wait", "Reset and restore", why));
    }
    if unrestored {
        let why = "Restore the last backup first".into();
        v.insert(1, readout("reset_unrestored", "Reset is off", why));
    }
    if !note.is_empty() {
        v.push(readout("restore_note", "Restore", note.into()));
    }
    if !left.is_empty() {
        v.push(readout("restore_left", "Not restored", left.into()));
    }
    v
}

/// The file in the backup folder listing what the last restore left out, one item a line.
const NOT_RESTORED: &str = "not-restored.txt";

/// The "Not restored" readout, which wraps: the items, or when they take over 120 characters,
/// how many and the file in the backup folder `dir` that lists them all.
fn left_readout(left: &[String], dir: &std::path::Path) -> String {
    let all = left.join(", ");
    if all.len() <= 120 {
        all
    } else {
        let list = dir.join(NOT_RESTORED);
        format!("{} items, listed in {}", left.len(), list.display())
    }
}

/// A refused restore write, named for the "Not restored" list.
fn restore_item(write: &RestoreWrite) -> String {
    match write {
        RestoreWrite::Frame(name, _) => name.clone(),
        RestoreWrite::Slot(layer, slot, _) => match key_label(usize::from(*slot)) {
            Some((side, label)) => format!("{side}{label} ({})", layer.label()),
            None => {
                let knob = KNOB.iter().find(|k| k.2 == *slot);
                let name = knob.map_or(format!("slot {slot}"), |k| k.0.into());
                format!("{name} ({})", layer.label())
            }
        },
        RestoreWrite::Macro(slot, ..) => format!("macro {}", slot + 1),
        RestoreWrite::Picture(..) => "per-key picture".into(),
    }
}

/// The folders a factory reset's backup goes in: `ak820max-reset-<unix secs>`.
/// shortcut: one folder series for every AK820 MAX; add the board's USB path to the name if
/// two are ever plugged in, so one's restore can't pick the other's backup.
const RESET_DIR: &str = "ak820max-reset-";

/// The mark a restore that ran to the end leaves in its backup folder. Until it's there, a new
/// reset is refused: its backup of the factory state would become the newest and hide this one.
const RESTORED: &str = "restored";

/// What a factory reset loses that this driver can read, saved just before it so a restore
/// finds it after a restart too. Layers by `Layer::index`; `extra` is device layers 5..7 (UI
/// layer 2's key-mode rows), kept for the record.
#[derive(Debug, Clone, PartialEq)]
pub struct ResetBackup {
    layers: [Keymap; 6],
    extra: [Keymap; 3],
    /// Raw 256-byte blobs by slot.
    macros: Vec<Vec<u8>>,
    /// The settings' write frames, by name (`settings_frames`).
    settings: Vec<(String, Report)>,
    /// The per-key picture, when the board showed it (picture mode).
    picture: Option<[[u8; 3]; 128]>,
}

/// The settings a backup holds, in the order a restore writes them: the active layer before
/// the switch preset, which belongs to a layer and is written for layer 0 only.
const SETTINGS: [&str; 6] = [
    "lighting", "options", "debounce", "sleep", "layer", "preset",
];

/// Each of `SETTINGS`' write frames for `s`; `None` where its value doesn't encode.
fn settings_frames(s: &State) -> Vec<(&'static str, Option<Report>)> {
    let options = [0, s.options[0], s.options[1], s.options[2]];
    let frames = [
        encode_ledparam(&s.led),
        Some(packet(op::SET_KBOPTION, &options)),
        encode_debounce(s.debounce),
        encode_sleep(s.sleep),
        encode_layer(s.profile),
        encode_hall_preset(s.hall_preset),
    ];
    SETTINGS.into_iter().zip(frames).collect()
}

/// A backed-up settings frame rebuilt through its encoder from its own bytes; equal to it only
/// if it's exactly what `settings_frames` writes under that name (opcode, ranges, checksum).
fn rebuild_setting(name: &str, r: &Report) -> Option<Report> {
    match name {
        "lighting" => encode_ledparam(&LedParam {
            mode: r[1],
            speed: r[2],
            brightness: r[3],
            flags: r[4],
            rgb: [r[5], r[6], r[7]],
        }),
        "options" => Some(packet(op::SET_KBOPTION, &[0, r[2], r[3], r[4]])),
        "debounce" => encode_debounce(r[2]),
        "sleep" => {
            encode_sleep([0, 1, 2, 3].map(|i| u16::from_le_bytes([r[8 + 2 * i], r[9 + 2 * i]])))
        }
        "preset" => encode_hall_preset(r[1]),
        "layer" => encode_layer(r[1]),
        _ => None,
    }
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    s.len()
        .is_multiple_of(2)
        .then(|| {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
                .collect()
        })
        .flatten()
}

impl ResetBackup {
    /// Writes the backup to `dir` durably: into a hidden `.<name>.partial` folder beside it,
    /// every file and the folder synced, then renamed into place and the parent synced. A
    /// failed save removes the partial folder, which `latest_reset_backup` never picks.
    fn save(&self, dir: &std::path::Path) -> io::Result<()> {
        let no_name = || io::Error::other("a backup folder needs a name and a parent");
        let parent = dir.parent().ok_or_else(no_name)?;
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(no_name)?;
        let partial = parent.join(format!(".{name}.partial"));
        let _ = std::fs::remove_dir_all(&partial);
        let moved = self
            .write_parts(&partial)
            .and_then(|()| std::fs::rename(&partial, dir));
        if moved.is_err() {
            let _ = std::fs::remove_dir_all(&partial);
            return moved;
        }
        // not known to be on disk: gone again, so it can't stand as a backup
        let synced = std::fs::File::open(parent).and_then(|f| f.sync_all());
        if synced.is_err() {
            let _ = std::fs::remove_dir_all(dir);
        }
        synced
    }

    /// `save` for the reset, which goes ahead only once the backup has read back whole. The error
    /// says so: the system's own ("No space left on device") would read as the keyboard's.
    fn save_checked(&self, dir: &std::path::Path) -> io::Result<()> {
        self.save(dir).map_err(|e| {
            io::Error::other(format!(
                "backing up to {} failed ({e}), so no reset was sent",
                dir.display()
            ))
        })?;
        match Self::load(dir) {
            Ok(back) if back == *self => Ok(()),
            // gone again, so it doesn't stand as an unrestored backup that blocks the next try
            read => {
                let _ = std::fs::remove_dir_all(dir);
                let why = read.err().map_or("it differs".into(), |e| e.to_string());
                Err(io::Error::other(format!(
                    "the backup didn't read back whole ({why}), so no reset was sent"
                )))
            }
        }
    }

    fn write_parts(&self, dir: &std::path::Path) -> io::Result<()> {
        let flat = |m: &Keymap| m.as_flattened().to_vec();
        let mut files = Vec::new();
        for layer in Layer::ALL {
            files.push((
                format!("{}.bin", layer.id()),
                flat(&self.layers[layer.index()]),
            ));
        }
        for (i, m) in self.extra.iter().enumerate() {
            files.push((format!("layer{}.bin", i + 5), flat(m)));
        }
        for (i, m) in self.macros.iter().enumerate() {
            files.push((format!("macro-{:02}.bin", i + 1), m.clone()));
        }
        let mut lines: String = self
            .settings
            .iter()
            .map(|(name, r)| format!("{name} {}\n", to_hex(r)))
            .collect();
        // the picture's line says whether it was backed up, so a lost picture.bin is noticed
        lines += if self.picture.is_some() {
            "picture yes\n"
        } else {
            "picture no\n"
        };
        files.push(("settings.txt".into(), lines.into_bytes()));
        if let Some(p) = &self.picture {
            files.push(("picture.bin".into(), p.concat()));
        }
        write_backup(dir, files)
    }

    /// Reads a backup back, refusing one with a missing, wrong-sized or extra part: every
    /// keymap and macro, the six `SETTINGS` in order, and the picture its line names. Other
    /// files (`restore-plan.txt`, the restored mark) are ignored.
    fn load(dir: &std::path::Path) -> io::Result<Self> {
        let bad = |what: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {what} is missing or damaged", dir.display()),
            )
        };
        let keymap = |name: &str| -> io::Result<Keymap> {
            let b = std::fs::read(dir.join(name)).map_err(|_| bad(name))?;
            let mut m = [[0; 4]; 128];
            (b.len() == 512).then_some(()).ok_or_else(|| bad(name))?;
            for (slot, code) in m.iter_mut().zip(b.chunks(4)) {
                slot.copy_from_slice(code);
            }
            Ok(m)
        };
        let mut layers = [[[0; 4]; 128]; 6];
        for layer in Layer::ALL {
            layers[layer.index()] = keymap(&format!("{}.bin", layer.id()))?;
        }
        let extra = [
            keymap("layer5.bin")?,
            keymap("layer6.bin")?,
            keymap("layer7.bin")?,
        ];
        let macros = (1..=MACRO_SLOTS)
            .map(|n| {
                let name = format!("macro-{n:02}.bin");
                let b = std::fs::read(dir.join(&name)).map_err(|_| bad(&name))?;
                (b.len() == MACRO_BYTES)
                    .then_some(b)
                    .ok_or_else(|| bad(&name))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let text =
            std::fs::read_to_string(dir.join("settings.txt")).map_err(|_| bad("settings.txt"))?;
        let mut lines = text.lines();
        let settings = SETTINGS
            .iter()
            .map(|want| {
                let (name, hex) = lines.next()?.split_once(' ')?;
                let r: Report = from_hex(hex)?.try_into().ok()?;
                // only the frame its own encoder builds goes out under that name
                (name == *want && rebuild_setting(name, &r) == Some(r))
                    .then(|| (name.to_string(), r))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("settings.txt"))?;
        let has_picture = match (lines.next(), lines.next()) {
            (Some("picture yes"), None) => true,
            (Some("picture no"), None) => false,
            _ => return Err(bad("settings.txt")),
        };
        let picture = match has_picture.then(|| std::fs::read(dir.join("picture.bin"))) {
            None => None,
            Some(Ok(b)) if b.len() == USERPIC_BYTES => {
                let mut p = [[0; 3]; 128];
                for (c, rgb) in p.iter_mut().zip(b.chunks(3)) {
                    c.copy_from_slice(rgb);
                }
                Some(p)
            }
            Some(_) => return Err(bad("picture.bin")),
        };
        Ok(Self {
            layers,
            extra,
            macros,
            settings,
            picture,
        })
    }
}

/// The newest reset backup under `root`, if any.
fn latest_reset_backup(root: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|e| Some((reset_secs(&e.path())?, e.path())))
        .max_by_key(|(secs, _)| *secs)
        .map(|(_, path)| path)
}

/// The number a reset backup folder is named by (`RESET_DIR` and unix seconds).
fn reset_secs(dir: &std::path::Path) -> Option<u64> {
    dir.file_name()?
        .to_str()?
        .strip_prefix(RESET_DIR)?
        .parse()
        .ok()
}

/// When a reset's backup was made, for "Last backup": local time, else its folder's name.
fn backup_time(secs: u64) -> String {
    let at = libc::time_t::try_from(secs).ok();
    match at.and_then(|s| local_time_at(s).ok()) {
        Some((y, [mo, d, h, mi, _])) => format!("{y}-{mo:02}-{d:02} {h:02}:{mi:02}"),
        None => format!("{RESET_DIR}{secs}"),
    }
}

/// One write of a restore, each through the path that guards it.
#[derive(Debug, Clone, PartialEq)]
enum RestoreWrite {
    Frame(String, Report),
    Slot(Layer, u8, [u8; 4]),
    Macro(u8, u16, Vec<Step>),
    /// The stored picture's number and colours.
    Picture(u8, Box<[[u8; 3]; 128]>),
}

/// What a restore writes to bring the board from `now` (and the keymaps and macros loaded
/// since the reset) back to `backup`, and what it can't put back. Settings first, in
/// `SETTINGS` order, then the keymaps, macros and picture. The switch preset goes only when
/// the backup's layer is 0 (`layer_guard`), after the layer frame has put the board there.
/// shortcut: the rows of mod-tap and DKS keys (layers 1..3, 5..7) aren't restored: the reset
/// clears the key modes too (seen 2026-12-30), and rows without their mode do nothing. Restore
/// both together if someone needs it.
fn plan_restore(
    backup: &ResetBackup,
    now: &State,
    stored: &Stored,
) -> (Vec<RestoreWrite>, Vec<String>) {
    let mut writes = Vec::new();
    let mut skipped = Vec::new();
    let current: Vec<_> = settings_frames(now);
    let same = |name: &str, frame: &Report| {
        current
            .iter()
            .any(|(n, f)| *n == name && *f == Some(*frame))
    };
    let layer = backup.settings.iter().find(|(n, _)| n == "layer");
    let layer_moves = layer.is_some_and(|(n, f)| !same(n, f));
    for (name, frame) in &backup.settings {
        if name == "preset" {
            if layer.is_none_or(|(_, f)| f[1] != 0) {
                let was = HALL_PRESETS
                    .get(usize::from(frame[1]))
                    .unwrap_or(&"unknown");
                skipped.push(format!(
                    "switch preset (was {was}; it can only be set with Layer 1 active)"
                ));
                continue;
            }
            // after a layer change, the preset read now was another layer's
            if same(name, frame) && !layer_moves {
                continue;
            }
        } else if same(name, frame) {
            continue;
        }
        writes.push(RestoreWrite::Frame(name.clone(), *frame));
    }
    for layer in [Layer::Base1, Layer::Base2, Layer::Fn] {
        let Some(map) = stored.layers[layer.index()] else {
            skipped.push(format!("{} (not loaded)", layer.label()));
            continue;
        };
        for (slot, (want, got)) in backup.layers[layer.index()].iter().zip(map).enumerate() {
            if *want != got {
                writes.push(RestoreWrite::Slot(layer, slot as u8, *want));
            }
        }
    }
    let rows = Layer::AUX
        .iter()
        .any(|l| backup.layers[l.index()] != [[0; 4]; 128]);
    if rows || backup.extra.iter().any(|m| *m != [[0; 4]; 128]) {
        skipped.push("the extra actions of mod-tap and DKS keys".into());
    }
    // write_macro plays a macro at least once, so compare and plan what it sends
    let once = |(repeat, steps): (u16, Vec<Step>)| (repeat.max(1), steps);
    for (slot, blob) in backup.macros.iter().enumerate() {
        if stored.macros[slot].as_ref() == Some(blob) {
            continue;
        }
        let got = stored.macros[slot]
            .as_deref()
            .and_then(decode_macro_steps)
            .map(once);
        match decode_macro_steps(blob).map(once) {
            None => skipped.push(format!("macro {}", slot + 1)),
            want if want == got => {}
            Some((repeat, steps)) => writes.push(RestoreWrite::Macro(slot as u8, repeat, steps)),
        }
    }
    if let Some(p) = backup.picture {
        let lighting = backup.settings.iter().find(|(n, _)| *n == "lighting");
        let number = lighting.map_or(0, |(_, f)| f[4] >> 4);
        writes.push(RestoreWrite::Picture(number, Box::new(p)));
    }
    (writes, skipped)
}

/// Opens `node`, or after a re-enumeration (a factory reset may cause one) the board's vendor
/// node now on the same USB path. Any error searches: the old node may be gone, or now another
/// device's that this user can't open.
fn reopen(node: &hidraw::HidrawNode) -> io::Result<Hidraw> {
    Hidraw::open(node).or_else(|e| {
        let again = hidraw::find(VID, PID).into_iter().find(|n| {
            n.phys == node.phys
                && n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
        });
        Hidraw::open(&again.ok_or(e)?)
    })
}

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    Ok(hidraw::find(VID, PID)
        .into_iter()
        .filter(|n| {
            n.report_descriptor()
                .is_ok_and(|d| is_vendor_node(n.interface, &d))
        })
        .map(|node| {
            let id = format!("ajazz_ak820_max:{VID:04x}:{PID:04x}:{}", node.phys);
            let open = Box::new(move || reopen(&node));
            Box::new(Ak820Max::new(id, open, SystemClock(Instant::now()))) as Box<dyn Device>
        })
        .collect())
}

fn fn_keeps_normal() -> io::Error {
    refusal(
        io::ErrorKind::Unsupported,
        "Esc, Fn and any key set to Fn or Right Fn keep Normal or rapid trigger (a latched Fn \
         would act as Fn combos)",
    )
}

/// The id of a per-key colour control for stored picture `number`: "keys", "keys@2", "keys@3".
/// Colours and Apply are separate commands, with reads between them that follow the board, so
/// only the id says which picture was shown.
fn picture_control(id: &str, number: u8) -> String {
    match number {
        0 => id.into(),
        n => format!("{id}@{}", n + 1),
    }
}

/// `picture_control` back: the id and the picture's number.
fn control_picture(control: &str) -> Option<(&str, u8)> {
    let Some((id, n)) = control.split_once('@') else {
        return Some((control, 0));
    };
    let number = n.parse::<u8>().ok()?.checked_sub(1)?;
    let known = ["keys", "keys_apply", "keys_discard"].contains(&id)
        && usize::from(number) < direction_options(13).len();
    known.then_some((id, number))
}

/// As the Picture choice names it.
fn picture_name(number: u8) -> String {
    format!("Picture {}", number + 1)
}

/// A change meant for the effect the page showed.
fn effect_changed(mode: u8) -> io::Error {
    let name = EFFECTS.iter().find(|e| e.0 == mode);
    refusal(
        io::ErrorKind::InvalidInput,
        format!(
            "the keyboard now shows {}, so this wasn't changed",
            name.map_or("another effect", |e| e.1)
        ),
    )
}

fn picture_changed(number: u8) -> io::Error {
    let name = picture_name(number);
    refusal(
        io::ErrorKind::Unsupported,
        format!(
            "the keyboard's picture has changed, so the colours for {name} weren't uploaded: \
             choose {name}, then apply them again"
        ),
    )
}

/// The key's entries in layers 0..3, read fresh: its layer-1 action (the hold, a toggle's
/// action, DKS row 1), the mod-tap tap (layer 1) and DKS rows 3 and 4 (layers 2 and 3).
pub fn key_slots<T: Transport, C: Clock>(
    link: &mut Link<T, C>,
    slot: u8,
) -> io::Result<[[u8; 4]; 4]> {
    let (page, at) = (slot / 16, usize::from(slot % 16) * 4);
    let mut out = [[0; 4]; 4];
    for (layer, entry) in (0..=3).zip(out.iter_mut()) {
        let r = read_page(link, op::GET_KEYMATRIX, layer, page)?;
        entry.copy_from_slice(&r[at..at + 4]);
    }
    Ok(out)
}

/// The keyboard's name until it has said that it's the AK820 MAX.
const OTHER_MODEL: &str = "ROYUAN keyboard";

/// One AK820 MAX. Generic over the transport and the clock, so tests drive `set()` and
/// `controls()` against a simulated keyboard (the G733 driver does the same).
struct Ak820Max<T: Transport, C: Clock> {
    id: String,
    name: String,
    /// Opens the vendor interface; called again after a link drops.
    open: Box<dyn FnMut() -> io::Result<T> + Send>,
    /// The clock every link of this device shares, so `pacing` stays comparable.
    clock: C,
    /// The open link and the firmware revision it identified.
    link: Option<(Link<T, C>, String)>,
    /// Why the keyboard isn't supported, when the last one that answered is another model.
    other_model: Option<String>,
    /// The last link's firmware revision, for a cached state shown after it dropped.
    revision: String,
    state: Option<State>,
    host: Host,
    /// Pacing kept across links (see `Pacing`).
    pacing: Pacing,
    /// The picture was read back (or tried) on this link.
    picture_read: bool,
    /// That failed: the next refresh tries again, but no step of loading the keymaps, and no
    /// painted key.
    picture_failed: bool,
    /// Keymaps and macros read so far on this link.
    stored: Stored,
    /// The macros as last given to the page, so a save can't replace one it never showed.
    shown_macros: Vec<Option<Vec<u8>>>,
    /// The keymap action list; append-only for the device's lifetime (survives reopens).
    actions: Actions,
    /// This link's backup directory, made on its first keymap or macro write.
    backup_dir: Option<std::path::PathBuf>,
    /// The items (layers, macro slots) already saved there.
    backed_up: Vec<String>,
    /// A `background` slice loaded something, ran to its end (no command cut it short), and
    /// nothing was written since: the next `controls()` serves the cached state, with no
    /// transfer (#255). Also after a painted key, and after an animation ended, however it did,
    /// so its outcome shows.
    cached: bool,
    /// `state` and its picture were read over this link, with only painted keys since.
    current: bool,
    /// Why the last `background` slice stopped with an error, until a slice loads again.
    load_error: Option<String>,
    /// Whether the first `controls()` (detection) has run; it skips the stored-picture read.
    detected: bool,
    /// This board's section in `KEY_MODES`, and its marks (`load_marks`).
    modes_key: String,
    marks: Option<[Mark; 128]>,
    /// Where backups go (`backup_root()`; a scratch folder in tests): each link's keymap and
    /// macro backups, and a factory reset's folders.
    reset_root: std::path::PathBuf,
    /// No reopen before this, after a factory reset (the board is busy, may re-enumerate).
    reset_until: Option<Duration>,
    /// What the last restore did, for its readout.
    restore_note: String,
    /// What the last restore left out (`left_readout`).
    restore_left: String,
    /// The animation being uploaded (`background` sends it), and how the last one ended.
    animation: Option<animation::Animation>,
    animation_note: String,
    /// An upload was cut off after the announce, and none has gone through since: the keyboard
    /// holds an incomplete animation.
    animation_cut: bool,
    /// Each key's last landed switch record, of this run or an earlier one (`load_values`).
    values: Vec<Option<HallKey>>,
    /// The landed switch records no save has kept yet, by key layer (0x85) and slot.
    unsaved_hall: BTreeMap<(u8, u8), HallKey>,
}

/// Waits out the silence after the last write, as the next start knows nothing of it: its first
/// read, too soon, could stall the endpoint until a replug (#11).
impl<T: Transport, C: Clock> Drop for Ak820Max<T, C> {
    fn drop(&mut self) {
        let pacing = self.link.as_ref().map_or(self.pacing, |(l, _)| l.pacing());
        let left = pacing.quiet_until.saturating_sub(self.clock.now());
        if !left.is_zero() {
            self.clock.sleep(left);
        }
    }
}

impl<T: Transport, C: Clock + Clone> Ak820Max<T, C> {
    fn new(id: String, open: Box<dyn FnMut() -> io::Result<T> + Send>, clock: C) -> Self {
        Self {
            id,
            name: OTHER_MODEL.into(),
            other_model: None,
            open,
            clock,
            link: None,
            revision: String::new(),
            state: None,
            host: Host {
                hall2_last: load_values(KEY_MODES_ID, 4),
                ..Host::default()
            },
            pacing: Pacing::default(),
            picture_read: false,
            picture_failed: false,
            stored: Stored::new(),
            shown_macros: Stored::new().macros,
            actions: Actions::default(),
            backup_dir: None,
            backed_up: Vec::new(),
            cached: false,
            current: false,
            load_error: None,
            detected: false,
            modes_key: KEY_MODES_ID.into(),
            marks: load_marks(KEY_MODES_ID),
            reset_root: backup_root(),
            reset_until: None,
            restore_note: String::new(),
            restore_left: String::new(),
            animation: None,
            animation_note: String::new(),
            animation_cut: false,
            values: load_values(KEY_MODES_ID, 0),
            unsaved_hall: BTreeMap::new(),
        }
    }

    /// Whether the key may be in an `ADVANCED` mode: set so this session, marked by an earlier
    /// run, or the marks can't be read.
    fn maybe_advanced(&self, slot: u8) -> bool {
        let slot = usize::from(slot);
        self.host.hall[slot].is_some_and(|k| ADVANCED.contains(&k.mode))
            || self.marks.is_none_or(|m| m[slot].mode != 0)
    }

    /// The key's mode as far as this app knows: this session's, else its landed mark, else
    /// Normal. `None` for a tentative mark or unreadable marks.
    fn known_mode(&self, slot: u8) -> Option<u8> {
        let slot = usize::from(slot);
        match (self.host.hall[slot], self.marks.map(|m| m[slot])) {
            (Some(k), _) => Some(k.mode),
            (None, Some(Mark { mode, landed })) if landed || mode == 0 => Some(mode),
            _ => None,
        }
    }

    /// Why the values of a key known only by its mark can't be changed yet; `None` for every
    /// other key.
    fn known_by_mark(&self, slot: usize) -> Option<io::Error> {
        let mark = self.marks.and_then(|m| m.get(slot).copied());
        let Mark { mode, landed } = mark.filter(|m| m.mode != 0)?;
        if self.host.hall_key(slot).is_some() {
            return None;
        }
        let last = self.values.get(slot).copied().flatten();
        let name = MODE_BYTES
            .iter()
            .position(|m| *m == mode)
            .map_or("an advanced mode", |n| HALL_MODES[n]);
        let key = key_name(slot);
        let was = if landed {
            format!("was set to {name} before")
        } else {
            format!("may be in {name}")
        };
        let last = last.unwrap_or(HALL_DEFAULT);
        let (lost, then) = match mode {
            MOD_TAP => (
                "its hold time isn't",
                format!(
                    " (the hold time then starts from {} ms)",
                    u32::from(last.mod_tap) * 10
                ),
            ),
            DKS if last.dks_maps == [0; 4] => (
                "its grid isn't",
                " (the grid then starts from the starting grid)".into(),
            ),
            DKS => (
                "its grid isn't",
                " (the grid then starts from the one last set here)".into(),
            ),
            _ => ("its settings aren't", String::new()),
        };
        Some(refusal(
            io::ErrorKind::Unsupported,
            format!(
                "{key} {was}, and {lost} known any more: pick its Key mode again \
                 first{then}"
            ),
        ))
    }

    /// Updates `hall_last`: the last landed records whose mode the marks confirm. Where they
    /// don't, a change failed halfway or another version changed the mode.
    fn recall_hall(&mut self) {
        let marks = self.marks;
        let confirmed = |(slot, key): (usize, &Option<HallKey>)| {
            let (key, mark) = ((*key)?, marks?[slot]);
            let same = if ADVANCED.contains(&key.mode) {
                mark.landed && mark.mode == key.mode
            } else {
                mark.mode == 0
            };
            same.then_some(key)
        };
        self.host.hall_last = self.values.iter().enumerate().map(confirmed).collect();
    }

    /// Keeps a switch record that landed, also for the next runs. The change itself is done, so
    /// a failed save is only told.
    fn keep_hall(&mut self, profile: u8, slot: u8, key: HallKey) {
        let (now, kept) = match profile {
            0 => (&mut self.host.hall, &mut self.values),
            _ => (&mut self.host.hall2, &mut self.host.hall2_last),
        };
        now[usize::from(slot)] = Some(key);
        kept[usize::from(slot)] = Some(key);
        self.unsaved_hall.insert((profile, slot), key);
        let id = values_id(&self.modes_key, profile);
        // read again, so what another board or a hand edit put there stays
        let saved = crate::config::try_load_in(KEY_MODES, &id).and_then(|old| {
            let mut new = old.clone();
            // with those an earlier save failed to keep
            let unsaved = self.unsaved_hall.range((profile, 0)..=(profile, u8::MAX));
            new.extend(unsaved.map(|((_, slot), k)| (slot.to_string(), hall_text(k))));
            match new == old {
                true => Ok(()),
                false => crate::config::save_in(KEY_MODES, &id, &new),
            }
        });
        match saved {
            Ok(()) => {
                self.unsaved_hall.retain(|(p, _), _| *p != profile);
                crate::config::dismiss_unsaved(&id);
            }
            Err(e) => crate::config::note_unsaved(
                &id,
                format!(
                    "The keyboard has the new switch values, but RGB GUI can't remember them \
                     after a restart: {e}"
                ),
            ),
        }
    }

    /// After a factory reset: what `keep_hall` kept is gone from the keyboard, or unknown.
    fn forget_hall(&mut self) {
        self.values = vec![None; 128];
        self.host.hall2_last = vec![None; 128];
        self.unsaved_hall.clear();
        for profile in [0, 4] {
            let id = values_id(&self.modes_key, profile);
            let cleared = crate::config::save_in(KEY_MODES, &id, &Default::default());
            if let Err(e) = cleared {
                // a section of its own, so `keep_hall`'s next save doesn't take the notice away
                crate::config::note_unsaved(
                    &format!("{id}/reset"),
                    format!(
                        "The keyboard was reset, but RGB GUI can't clear its old switch values \
                         and would use them after a restart: {e}. Close the app and delete the \
                         section [{id}] from {KEY_MODES}."
                    ),
                );
            }
        }
    }

    /// Saves the key's mark, re-reading the file first so other keys' marks (another board's,
    /// in this model's section) stay. Nothing is written if the mark is already so; a failed
    /// save keeps the old marks.
    fn mark(&mut self, slot: u8, mark: Mark) -> io::Result<()> {
        let mark = if mark.mode == 0 {
            Mark::default()
        } else {
            mark
        };
        let mut marks =
            load_marks(&self.modes_key).ok_or_else(|| unreadable_marks(&self.modes_key))?;
        self.marks = Some(marks);
        if marks[usize::from(slot)] == mark {
            return Ok(());
        }
        marks[usize::from(slot)] = mark;
        let saved = marks
            .iter()
            .enumerate()
            .filter(|(_, m)| m.mode != 0)
            .map(|(slot, m)| {
                let tentative = if m.landed { "" } else { "?" };
                (slot.to_string(), format!("{:02x}{tentative}", m.mode))
            })
            .collect();
        // before the change's first write, so nothing was sent
        crate::config::save_in(KEY_MODES, &self.modes_key, &saved).map_err(|e| {
            let why = "the key's mode has to be saved on this PC before it is set, and that failed";
            refusal(e.kind(), format!("{why}: {e}"))
        })?;
        self.marks = Some(marks);
        Ok(())
    }

    /// Whether every keymap layer and macro has been read on this link.
    fn all_loaded(&self) -> bool {
        self.stored.loaded() == (Layer::ALL.len(), usize::from(MACRO_SLOTS))
    }

    /// The keyboard's factory reset (#183), after a backup of everything it loses that this
    /// driver can read; a backup that can't be read or written refuses it. From the SET on the
    /// board may have reset, whatever the result, so every cache goes and the link stays shut
    /// for `RESET_QUIET`. After a SET that went through, that time is waited out here, so the
    /// read that follows finds the keyboard, and no error (#751). The key-mode marks go once the
    /// SET went through: the reset cleared F10's toggle (2026-12-30), and every mode is a byte
    /// of that same record. After a failed SET they stay: a wrong one only blocks Fn and refuses
    /// non-mode changes on that key until its Key mode is picked again.
    fn factory_reset(&mut self) -> io::Result<()> {
        if let Some(dir) =
            latest_reset_backup(&self.reset_root).filter(|d| !d.join(RESTORED).exists())
        {
            return Err(refusal(
                io::ErrorKind::Unsupported,
                format!(
                    "the last reset's backup ({}) hasn't been restored: restore it first, or \
                     move that folder out of {} to reset anyway",
                    dir.file_name().unwrap_or_default().to_string_lossy(),
                    self.reset_root.display()
                ),
            ));
        }
        let loading = || {
            refusal(
                io::ErrorKind::Other,
                "the keymaps and macros are still loading, and the backup needs them",
            )
        };
        self.link()?; // a reopen empties the caches, so check what's loaded after it
        if !self.all_loaded() {
            return Err(loading());
        }
        let (link, _) = self.link.as_mut().expect("opened above");
        let read = (|| -> io::Result<_> {
            // what the page loaded may be hours old: another program's changes since then would be
            // erased without a copy
            let stored = load_all(link)?;
            let state = read_state(link)?;
            // the page never loaded these to compare with, so they're read twice
            let extra = read_extra(link)?;
            if read_extra(link)? != extra {
                return Err(backup_unsure("the extra key layers"));
            }
            let picture = match state.led.mode {
                13 => {
                    let colors = read_picture(link)?;
                    if read_picture(link)? != colors {
                        return Err(backup_unsure("the picture"));
                    }
                    let colors = colors
                        .try_into()
                        .map_err(|_| io::Error::other("the per-key picture read back short"))?;
                    // the pages don't say whose they are (#327)
                    let now = decode_ledparam(&get(link, op::GET_LEDPARAM)?);
                    if now.is_none_or(|l| l.mode != 13 || l.flags >> 4 != state.led.flags >> 4) {
                        return Err(refusal(
                            io::ErrorKind::Other,
                            "the keyboard's picture changed during the backup, so no reset was \
                             sent: try again",
                        ));
                    }
                    Some(colors)
                }
                _ => None,
            };
            Ok((stored, state, extra, picture))
        })();
        let (stored, state, extra, picture) = read.map_err(|e| {
            self.drop_link();
            match e.raw_os_error() == Some(libc::ENODEV) || is_refusal(&e) {
                true => e, // the worker knows an unplugged keyboard by it; a refusal says so itself
                false => io::Error::new(e.kind(), format!("{e}, so no reset was sent")),
            }
        })?;
        // raw pages don't say whose they are: another program's empty ones, read at the same time,
        // would stand in the backup for what the reset erases (#1063)
        let same = stored.layers == self.stored.layers
            && stored
                .macros
                .iter()
                .zip(&self.stored.macros)
                .all(|m| match m {
                    (Some(a), Some(b)) => same_macro(a, b),
                    _ => false,
                });
        if !same {
            self.stored = stored; // the page shows them, and the next try compares with them
            return Err(backup_unsure("the keymap or a macro"));
        }
        let mut layers = [[[0; 4]; 128]; 6];
        for layer in Layer::ALL {
            layers[layer.index()] = stored.layers[layer.index()].ok_or_else(loading)?;
        }
        let macros = stored.macros.into_iter().collect::<Option<Vec<_>>>();
        let settings = settings_frames(&state)
            .into_iter()
            .map(|(name, frame)| {
                let frame = frame.ok_or_else(|| {
                    refusal(
                        io::ErrorKind::Unsupported,
                        format!(
                            "the {name} setting can't be backed up as read, so no reset was \
                             sent: change it first"
                        ),
                    )
                })?;
                Ok((name.to_string(), frame))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let backup = ResetBackup {
            layers,
            extra,
            macros: macros.ok_or_else(loading)?,
            settings,
            picture,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // a clock set back must not file it below the newest, which a restore picks
        let newest = latest_reset_backup(&self.reset_root).and_then(|d| reset_secs(&d));
        let secs = newest.map_or(now, |n| now.max(n + 1));
        let dir = self.reset_root.join(format!("{RESET_DIR}{secs}"));
        backup.save_checked(&dir)?;
        let (link, _) = self.link()?;
        let sent = link.factory_reset();
        self.drop_link();
        self.state = None;
        self.stored = Stored::new();
        // key colours painted but not applied stay, as over a replug
        let edits = std::mem::take(&mut self.host.edits);
        self.host = Host {
            edits,
            ..Host::default()
        };
        self.host.picture = self.host.edited(self.host.picture_number);
        self.forget_hall();
        // a failed save keeps them too, and `forget_hall` has told about the same file
        if sent.is_ok()
            && crate::config::save_in(KEY_MODES, &self.modes_key, &Default::default()).is_ok()
        {
            self.marks = Some([Mark::default(); 128]);
        }
        self.picture_read = false;
        self.backup_dir = None;
        self.backed_up.clear();
        self.restore_note.clear();
        self.restore_left.clear();
        self.reset_until = Some(self.clock.now() + RESET_QUIET);
        if sent.is_ok() {
            self.clock.sleep(RESET_QUIET);
        }
        sent.map_err(|e| {
            // not a bare system error at the end: the page would say to try again
            let why = format!(
                "{e}: the reset was sent, and the keyboard may have reset anyway. If it has, use \
                 \"Restore from backup\""
            );
            io::Error::new(e.kind(), why)
        })
    }

    /// Writes back what the newest reset backup has and the board now lacks (`plan_restore`),
    /// each write through its own guarded path. A refused write, or a macro the board keeps
    /// differently, is counted and named; any other error stops the restore.
    /// shortcut: the whole restore is one command, so a large keymap difference holds the
    /// worker (and every other device) for seconds per key; split it if that ever matters.
    fn restore(&mut self) -> io::Result<()> {
        self.restore_note.clear();
        self.restore_left.clear();
        let dir = latest_reset_backup(&self.reset_root).ok_or_else(|| {
            refusal(
                io::ErrorKind::Other,
                "no factory-reset backup to restore from",
            )
        })?;
        let backup = ResetBackup::load(&dir).map_err(|e| {
            let why = "so nothing was restored. Put the file back, or move that folder elsewhere \
                       to reset without it";
            refusal(e.kind(), format!("{e}, {why}"))
        })?;
        self.link()?; // a reopen empties the caches, so check what's loaded after it
        if !self.all_loaded() {
            return Err(refusal(
                io::ErrorKind::Other,
                "the keymaps and macros are still loading",
            ));
        }
        let (link, _) = self.link.as_mut().expect("opened above");
        // what the page loaded may be hours old: what another program changed since would stay
        // changed, unnamed. With no `left` in it, each layer is also saved before its first write.
        let read = load_all(link).and_then(|stored| Ok((stored, read_state(link)?)));
        let (stored, now) = read.inspect_err(|_| {
            self.drop_link();
            self.restore_note = "Stopped; changes restored: 0".into();
        })?;
        self.stored = stored;
        let (writes, mut left) = plan_restore(&backup, &now, &self.stored);
        let (mut done, mut refused) = (0, 0);
        for write in writes {
            let item = restore_item(&write);
            match self.restore_write(write) {
                Ok(written) => done += usize::from(written),
                // a guard's refusal: counted and named, and the restore goes on
                Err(e)
                    if e.raw_os_error().is_none()
                        && matches!(
                            e.kind(),
                            io::ErrorKind::Unsupported
                                | io::ErrorKind::InvalidInput
                                | io::ErrorKind::PermissionDenied
                        ) =>
                {
                    refused += 1;
                    left.push(item);
                }
                // written, but it reads back different: named, and the rest still goes
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    refused += 1;
                    left.push(format!("{item} (reads back different)"));
                }
                Err(e) => {
                    if e.raw_os_error().is_some() {
                        self.drop_link();
                    }
                    self.restore_note = format!("Stopped; changes restored: {done}");
                    return Err(if done > 0 { after_write(e) } else { e });
                }
            }
        }
        self.restore_note = match (done, refused) {
            (0, 0) if left.is_empty() => "Nothing differs from the backup".into(),
            (done, 0) => format!("Changes restored: {done}"),
            (done, refused) => format!("Changes restored: {done}, refused: {refused}"),
        };
        let list = dir.join(NOT_RESTORED);
        let _ = if left.is_empty() {
            std::fs::remove_file(list)
        } else {
            std::fs::write(list, left.join("\n") + "\n")
        };
        self.restore_left = left_readout(&left, &dir);
        // ran to the end: a new reset may now back up over this one
        std::fs::write(dir.join(RESTORED), b"").map_err(|e| {
            io::Error::other(format!(
                "the restore is done, but the mark that says so couldn't be written to {} ({e}), \
                 so a new reset stays off",
                dir.display()
            ))
        })
    }

    /// One write of a restore; `false` when the board already had it. What a key, a macro (#335)
    /// or the picture replaces is backed up first.
    fn restore_write(&mut self, write: RestoreWrite) -> io::Result<bool> {
        match write {
            RestoreWrite::Frame(name, frame) => {
                if name == "preset" {
                    // it lands on the layer the board is on now: read that, as set() does
                    layer_guard(&self.fresh_layer()?, "switch presets")?;
                }
                let (link, _) = self.link()?;
                link.write(&frame)?;
                self.remember(&frame); // the cache follows every SET that lands (#234)
            }
            RestoreWrite::Slot(layer, slot, code) => self.write_slot(layer, slot, code, None)?,
            RestoreWrite::Macro(slot, repeat, steps) => {
                let loaded = self.stored.macros[usize::from(slot)].clone();
                let now = self.read_macro_now(slot)?;
                // an empty answer may be another program's, so what was loaded is saved too
                for old in loaded.iter().chain([&now]).filter(|m| !macro_is_empty(m)) {
                    self.backup_again(&format!("macro-{:02}", slot + 1), old)?;
                }
                let (link, _) = self.link.as_mut().expect("just read");
                write_macro(link, &mut self.stored, slot, repeat, &steps)?;
            }
            RestoreWrite::Picture(number, colors) => {
                // the pages carry no picture number (#327): the backup's lighting frame, before
                // it, selected this one, so it's checked again before the first page and after
                // the last
                let (link, _) = self.link()?;
                let stored = read_picture(link)?;
                // read again before it's replaced: the answers name no picture (#1083)
                let sure = stored[..] == colors[..] || same_keys(&stored, &read_picture(link)?);
                if !self.picture_selected(number)? {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the keyboard shows another picture",
                    ));
                }
                if !sure {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the picture read differently the second time",
                    ));
                }
                if stored[..] == colors[..] {
                    return Ok(false);
                }
                self.backup_again(&format!("picture-{}", number + 1), &stored.concat())?;
                let (link, _) = self.link()?;
                link.write_pages(&encode_userpic(&colors))?;
                if !self.picture_selected(number)? {
                    // no refusal: pages went out, so the restore stops and can be run again
                    return Err(io::Error::other(format!(
                        "the keyboard's picture changed during the upload, so {} and the one \
                         shown now may have wrong colours: restore again",
                        picture_name(number)
                    )));
                }
                // the page shows what's on the board now, so Apply finds it as shown (#364), under
                // the colours painted but not applied
                self.host.picture_number = number;
                self.show_picture(colors.to_vec());
                self.picture_read = true;
            }
        }
        Ok(true)
    }

    fn link(&mut self) -> io::Result<&mut (Link<T, C>, String)> {
        if self.link.is_none() {
            if self.reset_until.is_some_and(|t| self.clock.now() < t) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the keyboard is resetting",
                ));
            }
            self.reset_until = None;
            self.other_model = None;
            let mut link = Link::resume((self.open)()?, self.clock.clone(), self.pacing);
            let revision = identify(&mut link).inspect_err(|e| {
                if e.kind() == io::ErrorKind::Unsupported {
                    self.other_model = Some(e.to_string());
                    self.name = OTHER_MODEL.into();
                }
            })?;
            self.name = "AJAZZ AK820 MAX".into();
            if revision == FN_FACTORY_REVISION {
                for (slot, code) in FN_FACTORY {
                    self.actions.decode(code, Layer::Fn, slot);
                }
            }
            self.revision = revision.clone();
            self.link = Some((link, revision));
            self.picture_read = false;
            // the board may have changed while the link was down (another tool, a replug)
            self.stored = Stored::new();
            self.backup_dir = None;
            self.backed_up.clear();
        }
        Ok(self.link.as_mut().expect("just opened"))
    }

    /// The last state read, with the key layer read fresh from 0x85: a layer changed on the
    /// keyboard since the last refresh must not pass a layer-0 write. The fresh value is kept,
    /// so the next refresh greys the layer-0 controls.
    fn fresh_layer(&mut self) -> io::Result<State> {
        let (link, _) = self.link()?;
        let profile = get(link, op::GET_PROFILE).inspect_err(|_| self.drop_link())?[1];
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| io::Error::other("state not read yet"))?;
        state.profile = profile;
        Ok(state.clone())
    }

    /// The last state read, with the register a setting write depends on read fresh and kept:
    /// 0x85 for the layer, 0x91 for debounce, 0x92 for the sleep times, 0x86 for the options.
    fn fresh_setting(&mut self, control: &str) -> io::Result<State> {
        if control == "layer" {
            return self.fresh_layer();
        }
        let opcode = match control {
            "debounce" => op::GET_DEBOUNCE,
            "backlight" | "win_lock" => op::GET_KBOPTION,
            _ => op::GET_SLEEP,
        };
        let (link, _) = self.link()?;
        let reply = get(link, opcode).inspect_err(|_| self.drop_link())?;
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| io::Error::other("state not read yet"))?;
        match opcode {
            op::GET_DEBOUNCE => state.debounce = reply[2],
            op::GET_KBOPTION => state.options = [reply[2], reply[3], reply[4]],
            _ => state.sleep = decode_sleep(&reply),
        }
        Ok(state.clone())
    }

    /// The last state read, with the layer (0x85) and switch preset (0x9D) read fresh and kept.
    fn fresh_switches(&mut self) -> io::Result<State> {
        self.fresh_layer()?;
        let (link, _) = self.link()?;
        let preset = get(link, op::GET_HALL_PRESET).inspect_err(|_| self.drop_link())?[1];
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| io::Error::other("state not read yet"))?;
        state.hall_preset = preset;
        Ok(state.clone())
    }

    /// `fresh_switches`, refused if the board isn't on `profile`, the key layer the control's id
    /// stands for. Never compared with the last read: that follows the board.
    fn fresh_switches_on(&mut self, profile: u8) -> io::Result<State> {
        let state = self.fresh_switches()?;
        if state.profile != profile {
            return Err(refusal(
                io::ErrorKind::Unsupported,
                format!(
                    "the keyboard is on key layer {}, so a value for layer {} wasn't set",
                    if state.profile == 0 { 1 } else { 2 },
                    if profile == 0 { 1 } else { 2 }
                ),
            ));
        }
        Ok(state)
    }

    /// Keeps the cached state in step with a lighting or options SET that landed, so the next
    /// change builds on it: a scene sends its changes with no read between (#234).
    fn remember(&mut self, r: &Report) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        match r[0] {
            op::SET_LEDPARAM => {
                let led = LedParam {
                    mode: r[1],
                    speed: r[2],
                    brightness: r[3],
                    flags: r[4],
                    rgb: [r[5], r[6], r[7]],
                };
                state.led = led;
                if let Some(m) = self.host.modes.get_mut(usize::from(led.mode)) {
                    *m = Some(led);
                }
            }
            op::SET_KBOPTION => state.options = [r[2], r[3], r[4]],
            _ => {}
        }
    }

    /// The last state read, with the lighting read fresh from 0x87 and kept, also as its
    /// effect's own settings.
    fn fresh_led(&mut self) -> io::Result<State> {
        let (link, _) = self.link()?;
        let reply = get(link, op::GET_LEDPARAM).inspect_err(|_| self.drop_link())?;
        let led = decode_ledparam(&reply).ok_or_else(|| io::Error::other("no reply to 0x87"))?;
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| io::Error::other("state not read yet"))?;
        state.led = led;
        if let Some(m) = self.host.modes.get_mut(usize::from(led.mode)) {
            *m = Some(led);
        }
        Ok(state.clone())
    }

    /// Whether the board shows stored picture `number` now (fresh 0x87).
    fn picture_selected(&mut self, number: u8) -> io::Result<bool> {
        let led = self.fresh_led()?.led;
        Ok(led.mode == 13 && led.flags >> 4 == number)
    }

    /// The page's key colours: `stored`, as just read, under what the user set.
    fn show_picture(&mut self, stored: Vec<Rgb>) {
        self.host.picture = self.host.edited(self.host.picture_number);
        fill_unknown(&mut self.host.picture, &stored);
        self.host.picture_stored = Some(stored);
        self.picture_failed = false;
    }

    /// Closes the link after an error, keeping its pacing for the next one.
    fn drop_link(&mut self) {
        self.cached = false;
        self.current = false;
        if let Some((link, _)) = self.link.take() {
            self.pacing = link.pacing();
        }
    }

    /// After `KEY_MODES` couldn't be read: a fixed or restored file counts without a restart.
    fn reload_marks(&mut self) {
        if self.marks.is_none() {
            self.marks = load_marks(&self.modes_key);
            self.values = load_values(&self.modes_key, 0);
            self.host.hall2_last = load_values(&self.modes_key, 4);
        }
    }

    /// The controls for `state`, from what's cached: no transfer.
    fn assemble(&mut self, revision: &str, state: &State) -> Vec<Control> {
        self.host.upload_ready = self.upload_ready();
        self.host.layers_same = layers_same(&self.stored);
        // a missing file may be one that is just being replaced: only a change takes it as empty
        if crate::config::file_path(KEY_MODES).is_ok_and(|p| p.exists()) {
            self.reload_marks();
        }
        self.recall_hall();
        let mut controls = controls_for(revision, state, &self.host);
        if self.marks.is_none()
            && let Some(note) = controls.iter_mut().find(|c| c.id == "hall_note")
        {
            note.kind = Kind::Readout(format!("Unknown: fix {KEY_MODES} or restore its .bak"));
        }
        // a mode known only by its mark, as 1.1.0 and 1.2.0 left it: the key's other values stay
        // unknown (#1122)
        let modes = controls.iter_mut().find(|c| c.id == "hall_mode");
        if let Some(Kind::PerKeyValue { values, .. }) = modes.map(|c| &mut c.kind) {
            for (slot, shown) in (0..).zip(values).filter(|(_, v)| v.is_nan()) {
                let mode = self.known_mode(slot).filter(|m| *m != 0);
                if let Some(i) = MODE_BYTES.iter().position(|m| Some(*m) == mode) {
                    *shown = i as f32;
                }
            }
        }
        controls.extend(keymap_controls(&self.stored, &mut self.actions));
        self.shown_macros.clone_from(&self.stored.macros);
        if let Some(why) = self.load_error.as_ref().filter(|_| !self.all_loaded()) {
            // the refresh every 30 s starts it again
            let again = "RGB GUI tries again within 30 seconds";
            for c in controls.iter_mut() {
                if c.id == "keymap_state" {
                    c.kind = Kind::Readout(format!("Loading stopped: {why}. {again}"));
                } else if c.unavailable.as_deref() == Some(LOADING) {
                    c.unavailable = Some(format!("loading stopped; {again}"));
                }
            }
        }
        // the cached path serves these too
        let loaded = self.stored.loaded() == (Layer::ALL.len(), usize::from(MACRO_SLOTS));
        let latest = latest_reset_backup(&self.reset_root);
        controls.extend(reset_controls(
            loaded,
            latest.as_deref(),
            &self.restore_note,
            &self.restore_left,
        ));
        self.animation_control(&mut controls);
        controls
    }

    /// A layer as loaded. One that isn't is refused, as the page hasn't shown what a write would
    /// replace: idle time loads it right after the batch. Only one our own write un-loaded (its
    /// read-back failed) is read here, at ~1.7 s, so the rest of the batch goes on; refused if
    /// anything but the slot written is different now.
    fn load_layer(&mut self, layer: Layer) -> io::Result<Keymap> {
        self.link()?; // a reopen empties the caches
        if let Some(map) = self.stored.layers[layer.index()] {
            return Ok(map);
        }
        let (before, slot) = self.stored.unsure[layer.index()]
            .ok_or_else(|| not_loaded(layer, self.load_error.as_deref()))?;
        let (link, _) = self.link()?;
        let (opcode, a) = layer.read();
        let pages = read_pages(link, opcode, a, 0..KEYMAP_PAGES).inspect_err(|e| {
            if e.raw_os_error().is_some() {
                self.drop_link()
            }
        })?;
        let map = decode_keymap(&pages).ok_or_else(|| io::Error::other("a short layer"))?;
        if (0..map.len()).any(|i| i != usize::from(slot) && map[i] != before[i]) {
            return Err(self.stored.changed(layer));
        }
        self.stored.layers[layer.index()] = Some(map);
        Ok(map)
    }

    /// A macro slot as the board holds it now, whatever was loaded before.
    fn read_macro_now(&mut self, slot: u8) -> io::Result<Vec<u8>> {
        let (link, _) = self.link()?;
        let read = read_macro(link, slot, &|| false).inspect_err(|e| {
            if e.raw_os_error().is_some() {
                self.drop_link()
            }
        });
        let now = read?.expect("never stopped");
        self.stored.macros[usize::from(slot)] = Some(now.clone());
        Ok(now)
    }

    /// A macro slot as the board holds it now, for the write that follows. Refused, and loaded
    /// for the page, if a save would replace something else than the page showed (#335): another
    /// program may have changed it, or the link was reopened since. `None` if the slot already
    /// holds `new`.
    fn macro_to_replace(&mut self, slot: u8, new: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let at = usize::from(slot);
        let mut now = self.read_macro_now(slot)?;
        if macro_is_empty(&now) {
            // it may be another program's answer about an empty slot: read once more, with the
            // macro shown loaded in case that fails (#1098)
            self.stored.macros[at].clone_from(&self.shown_macros[at]);
            now = self.read_macro_now(slot)?;
        }
        let why = match &self.shown_macros[at] {
            _ if same_macro(new, &now) => return Ok(None),
            Some(shown) if same_macro(shown, &now) => return Ok(Some(now)),
            Some(shown) => {
                // an empty answer may be another program's, and the next save replaces the slot
                // unseen: what the page showed is saved now, or stays loaded (#1083)
                if macro_is_empty(&now) {
                    let shown = shown.clone();
                    self.backup_again(&format!("macro-{:02}", slot + 1), &shown)
                        .inspect_err(|_| self.stored.macros[at] = Some(shown.clone()))?;
                }
                "has changed on the keyboard"
            }
            None => "wasn't loaded yet",
        };
        Err(refusal(
            io::ErrorKind::Other,
            format!(
                "macro {} {why}, so nothing was saved; save again to replace it, or discard your \
             changes to see it",
                slot + 1
            ),
        ))
    }

    /// Saves what a write is about to replace, unless this item's newest backup on this link
    /// holds the same. Each goes into a file of its own ("macro-04", "macro-04-2", …); a failed
    /// backup refuses the write.
    fn backup_again(&mut self, first: &str, blob: &[u8]) -> io::Result<()> {
        let name = |n: usize| match n {
            0 => first.to_string(),
            n => format!("{first}-{}", n + 1),
        };
        let n = (0..)
            .position(|n| !self.backed_up.contains(&name(n)))
            .expect("endless");
        let newest = n
            .checked_sub(1)
            .zip(self.backup_dir.as_ref())
            .and_then(|(n, dir)| std::fs::read(dir.join(format!("{}.bin", name(n)))).ok());
        if newest.as_deref() == Some(blob) {
            return Ok(());
        }
        self.backup_item(&name(n), blob)
    }

    /// The binding writes a key mode needs before its record (the vendor's order), decided from
    /// one fresh read of layers 0..3 at the key after every refusal; nothing is written here.
    /// Mod-tap fills an empty tap slot (layer 1) with the key's layer-1 action, so a tap types
    /// as before; DKS keeps its action rows (layers 1..3) as they are; every row a mode doesn't
    /// use is emptied. A cached layer that disagrees with the fresh read is dropped and the
    /// change refused, so the decision and the skip agree. Esc and Fn take only Normal or
    /// rapid trigger, and the auxiliary path never writes them.
    /// shortcut: back to Normal keeps the layer-1 action as the user set it (the vendor
    /// restores the key's factory action, which this driver has no table for). A tap left
    /// from mod-tap isn't written back: it equals the old action only if never edited.
    fn plan_bindings(&mut self, slot: u8, mode: u8) -> io::Result<Vec<(Layer, [u8; 4])>> {
        if [0, 65].contains(&slot) {
            return Ok(Vec::new());
        }
        let (link, _) = self.link()?;
        let k = key_slots(link, slot).inspect_err(|_| self.drop_link())?;
        let targets = match mode {
            MOD_TAP if k[1] == [0; 4] => [k[0], [0; 4], [0; 4]],
            MOD_TAP => [k[1], [0; 4], [0; 4]],
            DKS => [k[1], k[2], k[3]],
            _ => [[0; 4]; 3],
        };
        // no Fn as an advanced key's own action, nor in any row it keeps: another tool may have
        // left one in layers 1..3, and a grid row would make it live
        if ADVANCED.contains(&mode) && fn_action(k[0]) || targets.iter().any(|t| fn_action(*t)) {
            return Err(fn_keeps_normal());
        }
        let i = usize::from(slot);
        let needed: Vec<(Layer, [u8; 4])> = Layer::AUX
            .into_iter()
            .zip(targets)
            .zip(&k[1..])
            .filter(|((_, want), now)| want != *now)
            .map(|((layer, want), _)| (layer, want))
            .collect();
        for (layer, _) in &needed {
            let cached = self.load_layer(*layer)?;
            let fresh = k[layer.index() - Layer::Tap1.index() + 1];
            if cached[i] != fresh {
                return Err(self.stored.changed(*layer));
            }
        }
        Ok(needed)
    }

    /// Writes one keymap slot unless it already holds `code`: Fn onto a layer-1 key that may
    /// latch is refused, the layer is backed up first unless it is as our last write on this link
    /// left it, and the write is verified by `write_key_slot_then`.
    /// `forget`: a key whose Hall values become unknown just before the SET goes out.
    fn write_slot(
        &mut self,
        layer: Layer,
        slot: u8,
        code: [u8; 4],
        forget: Option<u8>,
    ) -> io::Result<()> {
        // here, so every path that makes a layer-1 key Fn (a restore too) has the check
        if layer == Layer::Base1 && fn_action(code) && self.marks.is_none() {
            return Err(unreadable_marks(&self.modes_key));
        }
        if layer == Layer::Base1 && fn_action(code) && self.maybe_advanced(slot) {
            return Err(refusal(
                io::ErrorKind::Unsupported,
                format!(
                    "{} may be in a toggle, mod-tap or DKS mode: set its Key mode to Normal \
                     before making it Fn (a latched Fn would act as Fn combos)",
                    key_name(slot.into())
                ),
            ));
        }
        let map = self.load_layer(layer)?;
        if map[usize::from(slot)] == code {
            // already so, if the keyboard agrees
            let (link, _) = self.link.as_mut().expect("opened above");
            let read = read_unchanged(link, &mut self.stored, layer, slot);
            return read.map(drop).inspect_err(|e| {
                if e.raw_os_error().is_some() {
                    self.drop_link()
                }
            });
        }
        // a refused write leaves no backup file
        let report = layer.write(slot, code);
        if !report.is_some_and(|r| layer.write_ok(&r).is_ok()) {
            return Err(layer.refusal());
        }
        // our own changes need no backup; anything else since then came from another program
        if self.stored.left[layer.index()] != Some(map) {
            let bytes: Vec<u8> = map.iter().flatten().copied().collect();
            self.backup_again(layer.id(), &bytes)?;
        }
        self.link()?;
        let (link, _) = self.link.as_mut().expect("opened above");
        let hall = &mut self.host.hall;
        let before_set = || {
            if let Some(key) = forget {
                hall[usize::from(key)] = None;
            }
        };
        let written = write_key_slot_then(link, &mut self.stored, layer, slot, code, before_set);
        if written.is_ok() {
            self.stored.left[layer.index()] = self.stored.layers[layer.index()];
        }
        written.inspect_err(|e| {
            if e.raw_os_error().is_some() {
                self.drop_link()
            }
        })
    }

    /// Saves one item (a layer or a macro slot, as read on this link) before the first write
    /// to it on this link, so items loaded after earlier writes are backed up too. A failed
    /// backup refuses the write.
    fn backup_item(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        if self.backed_up.iter().any(|n| n == name) {
            return Ok(());
        }
        let dir = match &self.backup_dir {
            Some(dir) => dir.clone(),
            None => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                self.reset_root.join(format!("ak820max-{secs}"))
            }
        };
        let file = format!("{name}.bin");
        write_backup(&dir, [(&file, bytes)]).map_err(|e| {
            io::Error::other(format!(
                "backing up to {} failed ({e}), so the change stopped there",
                dir.join(&file).display()
            ))
        })?;
        self.backup_dir = Some(dir);
        self.backed_up.push(name.to_string());
        Ok(())
    }

    fn upload_ready(&self) -> bool {
        let pacing = self.link.as_ref().map_or(self.pacing, |(l, _)| l.pacing());
        let now = self.clock.now();
        pacing
            .last_upload
            .is_none_or(|t| now >= t + UPLOAD_INTERVAL)
    }
}

/// The Effect choice's index of the effect named `name`.
fn effect_index(name: &str) -> usize {
    EFFECTS
        .iter()
        .position(|e| e.1 == name)
        .expect("a known effect name")
}

/// A scene in at most four SETs: the backlight, then the effect, then its colour (and Rainbow's
/// speed). `set` reads the board before each one and skips what is already so; the last read
/// can't decide it here, as the backlight has its own Fn shortcut (#333). The cost is the upper
/// bound, 2.6 s per SET: the read, PRE_SET after it and POST_SET.
/// shortcut: one SET per change; `Device::apply_scene` (#225) could fold a lit scene into one
/// LEDPARAM frame if its seconds ever matter. Only the writes the lighting
/// controls use (LEDPARAM 0x07, the backlight option), never the per-key picture upload; the
/// board may keep LEDPARAM across a power-off (unverified).
/// The backlight option is global, so the plan is the same on either key layer.
fn scene_plan(scene: &Scene) -> ScenePlan {
    let set = |id: &str, v: Value| (id.to_string(), v);
    let backlight = set("backlight", Value::Bool(!matches!(scene, Scene::Off)));
    let effect = |name| set("effect", Value::Index(effect_index(name)));
    let (rest, fit): (Vec<(String, Value)>, Option<&str>) = match *scene {
        Scene::Off => (vec![], None),
        Scene::Static(c) => (vec![effect("Static"), set("colour", Value::Color(c))], None),
        // Wave with the Rainbow colour, seen moving on this board (#45's direction look and
        // #229's live check); the speed is set, so it never inherits a slow one. #229's still
        // rainbow was a later SET re-sending the old effect, fixed in `remember` (#234)
        Scene::Rainbow => (
            vec![
                effect("Wave"),
                set("colour_mode", Value::Index(RAINBOW)),
                set("speed", Value::Number(2.0)),
            ],
            None,
        ),
        Scene::TwoColour(a, _) => (
            vec![effect("Breathing"), set("colour", Value::Color(a))],
            Some("it breathes in the first colour; the keyboard has no two-colour effect"),
        ),
    };
    let changes: Vec<_> = std::iter::once(backlight).chain(rest).collect();
    let mut plan = match fit {
        None => ScenePlan::exact(changes),
        Some(why) => ScenePlan::close(changes, why),
    };
    plan.cost = (REPLY_DELAY + PRE_SET + POST_SET) * plan.changes.len() as u32;
    plan
}

impl<T: Transport + Send, C: Clock + Clone + Send> Device for Ak820Max<T, C> {
    // its state alone is 8 GETs at REPLY_DELAY each, about 1 s (#226)
    fn slow_read(&self) -> bool {
        true
    }
    fn scene(&self, scene: &Scene) -> ScenePlan {
        if self.animation.is_some() {
            return ScenePlan::unsupported(animation::BUSY);
        }
        if self.other_model.is_some() {
            return ScenePlan::unsupported("this keyboard isn't supported");
        }
        scene_plan(scene)
    }
    fn unsaved(&self) -> Option<String> {
        let pictures: Vec<_> = self.host.edits.keys().map(|n| picture_name(*n)).collect();
        (!pictures.is_empty()).then(|| format!("key colours not applied ({})", pictures.join(", ")))
    }
    fn id(&self) -> String {
        self.id.clone()
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Keyboard
    }
    fn gone(&self) -> bool {
        // where another model was, the AK820 MAX may be by now: a scene reads first, too (#757)
        let link = self.link.as_ref();
        self.other_model.is_some() || link.is_some_and(|(link, _)| link.transport.gone())
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        // right after a slice that only loaded keymaps or macros, the state read before holds;
        // and no read goes between an animation's pages
        if (std::mem::take(&mut self.cached) || self.animation.is_some())
            && let Some(state) = self.state.clone()
        {
            let revision = self.revision.clone();
            return Ok(self.assemble(&revision, &state));
        }
        let detection = !std::mem::replace(&mut self.detected, true);
        if let Err(e) = self.link() {
            // not a fault, and nothing to do about it
            let why = self.other_model.clone().ok_or(e)?;
            return Ok(vec![Control::new(
                "other_model",
                "This keyboard",
                Kind::Readout(why),
            )]);
        }
        let (link, revision) = self.link()?;
        let revision = revision.clone();
        let state = read_state(link).inspect_err(|_| self.drop_link())?;
        if let Some(m) = self.host.modes.get_mut(usize::from(state.led.mode)) {
            *m = Some(state.led);
        }
        // another stored picture became active: the cached colours belong to the old one
        let number = state.led.flags >> 4;
        if state.led.mode == 13 && self.host.picture_number != number {
            self.host.picture = self.host.edited(number);
            self.host.picture_number = number;
            self.host.picture_stored = None;
            self.picture_read = false;
        }
        // in picture mode 0x8C reads the stored picture back (seen on this board); once per
        // link if it works, and only into slots the user hasn't set, so unsaved edits survive
        if state.led.mode == 13 && (!self.picture_read || self.picture_failed) && !detection {
            self.picture_read = true;
            let (link, _) = self.link()?;
            if let Ok(stored) = read_picture(link) {
                // the pages don't say whose they are: if the picture changed meanwhile, they're
                // dropped and the next refresh reads again
                let now = get(link, op::GET_LEDPARAM).ok();
                let now = now.and_then(|r| decode_ledparam(&r));
                self.picture_read = now.is_some_and(|l| l.mode == 13 && l.flags >> 4 == number);
                if self.picture_read {
                    self.show_picture(stored);
                }
            } else {
                self.picture_failed = true;
            }
        }
        // keymaps and macros load in idle time (`background`), never here
        let controls = self.assemble(&revision, &state);
        let picture = state.led.mode == 13;
        self.state = Some(state);
        self.current = !picture || self.picture_read;
        Ok(controls)
    }

    /// Loads keymaps and macros in idle time (#239), one layer or macro at a time: at least one
    /// a call, then none started once `budget` is used. `stop()` is checked before every
    /// transfer, and a unit it cuts short is dropped. A closed link waits for the next command.
    /// An animation being uploaded goes first.
    fn background(&mut self, budget: Duration, stop: &dyn Fn() -> bool) -> io::Result<bool> {
        if self.animation.is_some() {
            self.animation_slice(budget, stop);
            return Ok(true);
        }
        let Some((link, _)) = self.link.as_mut() else {
            return Ok(false);
        };
        let start = self.clock.now();
        let mut loaded = false;
        while !(loaded && self.clock.now() - start >= budget) {
            match load_next(link, &mut self.stored, stop) {
                Ok(true) => loaded = true,
                Ok(false) => break,
                Err(e) => {
                    // a page that can't be read costs only its own layer or macro: a reopen
                    // forgets the loaded ones, and changes to them are refused then (#445)
                    if e.raw_os_error().is_some() {
                        self.drop_link();
                    }
                    self.load_error = Some(e.to_string());
                    return Err(e);
                }
            }
        }
        if loaded {
            self.load_error = None;
        }
        // a command that cut the slice may be a refresh: it reads the board
        // the first read left the stored picture out: the one after the first slice fetches it
        let picture = self.state.as_ref().is_some_and(|s| s.led.mode == 13) && !self.picture_read;
        self.cached = loaded && !stop() && !picture;
        Ok(loaded)
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        // or it broke off with this command already waiting: how it ended isn't shown yet, and a
        // read that fails now would leave the page with a running upload
        if self.animation.is_some() || self.cached && self.link.is_none() {
            return self.set_during_animation(control, value);
        }
        self.cached = false; // the read-back after a write reads the board
        let current = std::mem::take(&mut self.current);
        self.reload_marks();
        self.recall_hall();
        if self.state.is_none() {
            // after a factory reset; while the board is still busy, the read says so
            self.controls().map_err(|e| match control {
                "screen_picture" => refusal(e.kind(), e.to_string()), // see its arm
                _ => e,
            })?;
            if let Some(why) = &self.other_model {
                return Err(refusal(io::ErrorKind::Unsupported, why.as_str()));
            }
        }
        let invalid = || {
            refusal(
                io::ErrorKind::InvalidInput,
                format!("{control}: {value:?} not valid"),
            )
        };
        let (control, effect) = match control.strip_prefix("direction@") {
            Some(mode) => ("direction", mode.parse::<u8>().ok()),
            None => (control, None),
        };
        let (control, picture) = control_picture(control).ok_or_else(invalid)?;
        match (control, value) {
            // uploaded by "keys_apply", never per change (flash)
            ("keys", Value::LedColor(i, c)) if *i < self.host.picture.len() => {
                let edits = self.host.edits.entry(picture);
                let edits = edits.or_insert_with(|| vec![None; 128]);
                edits[*i] = Some(*c);
                if picture == self.host.picture_number {
                    self.host.picture[*i] = Some(*c);
                    // painted back: nothing to apply any more (#1197), if the colours are from
                    // this connection (#1213)
                    let fresh = self.link.is_some() && self.picture_read && !self.picture_failed;
                    let stored = self.host.picture_stored.as_ref().filter(|_| fresh);
                    if stored.is_some_and(|s| {
                        edits.iter().zip(s).all(|(e, s)| e.is_none_or(|e| e == *s))
                    }) {
                        self.host.edits.remove(&picture);
                    }
                }
                // nothing was sent for it
                (self.cached, self.current) = (current, current);
                Ok(())
            }
            ("keys_discard", Value::Trigger) => {
                self.host.edits.remove(&picture);
                if picture == self.host.picture_number {
                    match self.host.picture_stored.take() {
                        Some(stored) => {
                            self.show_picture(stored);
                            (self.cached, self.current) = (current, current); // nothing was sent
                        }
                        // the read after this fetches them, if the effect lets it
                        None => {
                            self.host.picture = self.host.edited(picture);
                            self.picture_read = false;
                        }
                    }
                }
                Ok(())
            }
            ("keys_apply", Value::Trigger) => {
                if !self.upload_ready() {
                    // a double-click: the first press has applied them all (#1121)
                    if !self.host.edits.contains_key(&picture) && self.picture_selected(picture)? {
                        return Ok(());
                    }
                    return Err(refusal(io::ErrorKind::WouldBlock, TOO_SOON));
                }
                // the pages carry no picture number: they land on the selected one, so it's read
                // before the first write, right before the first page and after the last
                let state = self.fresh_led()?;
                let select = (state.led.mode != 13)
                    .then(|| encode_change(&state, &self.host.modes, "effect", &Value::Index(12)))
                    .transpose()?;
                let selected = select.map_or(state.led.flags, |r| r[4]) >> 4;
                if [selected, self.host.picture_number] != [picture; 2] {
                    return Err(picture_changed(picture));
                }
                // once the effect is switched, what follows is no refusal any more
                let switched = select.is_some();
                let no = |e| if switched { after_write(e) } else { e };
                if let Some(select) = select {
                    let (link, _) = self.link()?;
                    link.write(&select).inspect_err(|_| self.drop_link())?;
                }
                // read right before it's replaced (#364): another program may have changed it, and
                // the keys the user didn't set keep the colour they have now
                let (link, _) = self.link()?;
                let stored = read_picture(link).inspect_err(|_| self.drop_link())?;
                // read again if it isn't what the page shows: the answers name no picture, so they
                // can be another program's (#1083)
                let known = self.host.picture_stored.as_ref();
                let mut sure = known.is_some_and(|k| same_keys(k, &stored));
                if !sure {
                    let (link, _) = self.link()?;
                    let again = read_picture(link).inspect_err(|_| self.drop_link())?;
                    sure = same_keys(&stored, &again);
                }
                if !self.picture_selected(picture)? {
                    return Err(no(picture_changed(picture)));
                }
                if !sure {
                    self.picture_read = false;
                    return Err(no(refusal(
                        io::ErrorKind::Other,
                        format!(
                            "{} read differently the second time, so your key colours weren't \
                             uploaded: close other programs that use the keyboard, then apply them \
                             again",
                            picture_name(picture)
                        ),
                    )));
                }
                let shown = self.host.picture_stored.take();
                self.show_picture(stored.clone());
                self.picture_read = true;
                let filled = self.host.picture.clone();
                let colors = picture_colors(&filled)
                    .ok_or_else(|| io::Error::other("per-key picture still has unknown keys"))?;
                if colors[..] == stored[..] {
                    self.host.edits.remove(&picture); // nothing to upload
                    return Ok(());
                }
                if shown.is_some_and(|shown| !same_keys(&shown, &stored)) {
                    return Err(no(refusal(
                        io::ErrorKind::Other,
                        format!(
                            "{} has changed on the keyboard, so your key colours weren't uploaded; \
                             apply them again to replace it",
                            picture_name(picture)
                        ),
                    )));
                }
                self.backup_again(&format!("picture-{}", picture + 1), &stored.concat())?;
                // all of it is unsaved until the upload is known to have landed there: a part of
                // it may be on the board, which then can't fill the keys the user didn't set
                self.host.edits.insert(picture, filled);
                self.host.picture_stored = None;
                let (link, _) = self.link()?;
                link.write_pages(&encode_userpic(&colors))
                    .inspect_err(|_| self.drop_link())?;
                if !self.picture_selected(picture)? {
                    let name = picture_name(picture);
                    return Err(io::Error::other(format!(
                        "the keyboard's picture changed during the upload, so {name} and the one \
                         shown now may have wrong colours: choose {name}, then apply them again"
                    )));
                }
                self.host.edits.remove(&picture);
                self.host.picture_stored = Some(colors.to_vec());
                Ok(())
            }
            ("screen_picture", Value::Picture(slot, pixels)) => {
                let slot = u8::try_from(*slot).ok().ok_or_else(invalid)?;
                let (start, pages) = encode_still(slot, pixels).ok_or_else(invalid)?;
                if !self.upload_ready() {
                    return Err(refusal(io::ErrorKind::WouldBlock, TOO_SOON));
                }
                // refusals, so the page doesn't call the stored picture incomplete
                let unsent = |e: io::Error| refusal(e.kind(), e.to_string());
                let (link, _) = self.link().map_err(unsent)?;
                if link.transport.gone() {
                    return Err(refusal(
                        io::ErrorKind::NotConnected,
                        "the keyboard was disconnected, so nothing was sent: try again",
                    ));
                }
                link.upload_screen(&start, &pages)
                    .inspect_err(|_| self.drop_link())
            }
            ("factory_reset", Value::Trigger) => self.factory_reset(),
            ("factory_restore", Value::Trigger) => self.restore(),
            (animation::ID, Value::Animation(frames, delay)) => {
                self.start_animation(frames, *delay)
            }
            (animation::ID, Value::Trigger) => Ok(()), // a cancel that came after the last page
            ("screen_clock", Value::Trigger) => {
                let (year, rest) = local_time()?;
                let report = encode_clock(year, rest).ok_or_else(invalid)?;
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())
            }
            ("hall_dks", Value::KeyGrid(i, cells)) => {
                let slot = KEYS.get(*i).ok_or_else(invalid)?.led_index;
                let maps = dks_maps(cells)
                    .ok_or_else(|| refusal(io::ErrorKind::InvalidInput, HOLD_MUST_END))?;
                let state = self.fresh_switches()?;
                layer_guard(&state, "switch settings")?;
                let dks = self.host.hall_key(slot.into()).filter(|k| k.mode == DKS);
                let custom = state.hall_preset == CUSTOM_PRESET;
                let (true, Some(key)) = (custom, dks) else {
                    // the page may show DKS for it already (#1168)
                    let marked = self.marks.is_some_and(|m| m[usize::from(slot)].mode == DKS);
                    if custom
                        && marked
                        && let Some(why) = self.known_by_mark(slot.into())
                    {
                        return Err(why);
                    }
                    return Err(refusal(
                        io::ErrorKind::Unsupported,
                        "set the key's mode to DKS (in the Custom preset) first",
                    ));
                };
                let key = HallKey {
                    dks_maps: maps,
                    ..key
                };
                let report = encode_hall_key(0, slot, &key).ok_or_else(invalid)?;
                self.host.hall[usize::from(slot)] = None;
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())?;
                self.keep_hall(0, slot, key);
                Ok(())
            }
            ("hall_preset", Value::Index(_)) => {
                let state = self.fresh_layer()?;
                let report = encode_change(&state, &self.host.modes, control, value)?;
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())
            }
            (c, Value::KeyValue(slot, v)) if c.starts_with("hall2_") => {
                // key layer 2 (#285): no key modes, so no marks and no action rows
                // shortcut: a mode or rows another tool set there are invisible; a record turns
                // the mode off and leaves the rows
                let c = c.replacen("hall2_", "hall_", 1);
                let hall = self.host.hall_on(4);
                if self.marks.is_none() && hall.get(*slot).is_some_and(|k| k.is_none()) {
                    // the record would send defaults for the key's other values
                    let why = read_marks(&self.modes_key).err().unwrap_or_default();
                    return Err(refusal(
                        io::ErrorKind::Unsupported,
                        format!(
                            "the key's other switch values aren't known, because the file with \
                             them can't be read ({why}): fix it or restore {KEY_MODES}.bak"
                        ),
                    ));
                }
                let state = self.fresh_switches_on(4)?;
                let (slot, key, report) = encode_hall_change(&state, &hall, &c, *slot, *v)?;
                self.host.hall2[usize::from(slot)] = None; // unknown until the write has landed
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())?;
                self.keep_hall(4, slot, key);
                Ok(())
            }
            (c, Value::KeyValue(slot, v)) if c.starts_with("hall_") => {
                // a key known only by its mark keeps that mode only through Key mode: a record
                // built here would send defaults for its hold time or grid, unknown since then
                let last = self.values.get(*slot).copied().flatten();
                let unknown = self.host.hall_key(*slot).is_none();
                if c != "hall_mode" && unknown && self.marks.is_none() {
                    return Err(unreadable_marks(&self.modes_key));
                }
                if c != "hall_mode"
                    && let Some(why) = self.known_by_mark(*slot)
                {
                    return Err(why);
                }
                let state = self.fresh_switches_on(0)?;
                // built on what the key had last. A mode the marks don't confirm isn't sent
                // again: a key without a mark counts as Normal
                let mut hall = self.host.hall.clone();
                if let Some(key) = hall.get_mut(*slot) {
                    let unconfirmed = last.map(|k| HallKey { mode: 0, ..k });
                    *key = self.host.hall_key(*slot).or(unconfirmed);
                }
                let (slot, key, report) = encode_hall_change(&state, &hall, c, *slot, *v)?;
                let needed = match c {
                    "hall_mode" => self.plan_bindings(slot, key.mode)?,
                    _ => Vec::new(),
                };
                // before the first SET, a change that fails halfway still blocks Fn but proves
                // nothing: into an advanced mode, its tentative mark (not over a landed one of
                // the same mode: the board is in it either way); out of one, the landed mark
                // goes tentative, as the board may have left that mode
                // read fresh and kept, as `mark()` does: another board or a restored .bak may
                // have changed it, and the Fn guard reads the kept copy. Unreadable, only a key
                // this run knows outside toggle, mod-tap and DKS goes on: any other may be in
                // one, and its mark couldn't be made tentative first (#243)
                let current = match load_marks(&self.modes_key) {
                    Some(marks) => {
                        self.marks = Some(marks);
                        marks[usize::from(slot)]
                    }
                    None if self.host.hall[usize::from(slot)]
                        .is_some_and(|k| !ADVANCED.contains(&k.mode)) =>
                    {
                        Mark::default()
                    }
                    None => return Err(unreadable_marks(&self.modes_key)),
                };
                let same = current
                    == Mark {
                        mode: key.mode,
                        landed: true,
                    };
                if ADVANCED.contains(&key.mode) && !same {
                    let tentative = Mark {
                        mode: key.mode,
                        landed: false,
                    };
                    self.mark(slot, tentative)?;
                } else if !ADVANCED.contains(&key.mode) && current.landed && current.mode != 0 {
                    let leaving = Mark {
                        landed: false,
                        ..current
                    };
                    self.mark(slot, leaving)?;
                }
                // the key's mode is unknown from the first SET until its record lands
                for (n, (layer, want)) in needed.into_iter().enumerate() {
                    let wrote = self.write_slot(layer, slot, want, Some(slot));
                    wrote.map_err(|e| if n > 0 { after_write(e) } else { e })?;
                }
                // unknown until the write is known to have landed; a failed write may have
                // landed partly, so the key goes back to unknown
                self.host.hall[usize::from(slot)] = None;
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())?;
                self.keep_hall(0, slot, key); // the board switches to custom (3)
                // the record landed: the mark says so, or goes for Normal and rapid trigger. A
                // failed save leaves the mark as it was: tentative after entering or leaving an
                // advanced mode, which blocks Fn and, after a restart, a tap, a DKS row or a
                // non-mode change until the key's mode is set again
                let landed = Mark {
                    mode: if ADVANCED.contains(&key.mode) {
                        key.mode
                    } else {
                        0
                    },
                    landed: true,
                };
                let _ = self.mark(slot, landed);
                Ok(())
            }
            (id, Value::Action(i, action)) if Layer::from_id(id).is_some() => {
                let layer = Layer::from_id(id).expect("matched");
                let slot = keymap_keys().get(*i).ok_or_else(invalid)?.1;
                let code = self.actions.encode(action, layer, slot)?;
                // before the mode: no mode lets these keys take one
                if layer.aux() && code != [0; 4] && layer.write(slot, code).is_none() {
                    return Err(layer.refusal());
                }
                let mode = self.known_mode(slot);
                let uses = match layer {
                    Layer::Tap1 => mode == Some(MOD_TAP) || mode == Some(DKS),
                    Layer::Dks3 | Layer::Dks4 => mode == Some(DKS),
                    _ => true,
                };
                if code != [0; 4] && !uses {
                    return Err(refusal(
                        io::ErrorKind::Unsupported,
                        format!(
                            "{} needs the {} key mode for this action (set with this app)",
                            key_name(slot.into()),
                            if layer == Layer::Tap1 {
                                "Mod-tap or DKS"
                            } else {
                                "DKS"
                            }
                        ),
                    ));
                }
                self.write_slot(layer, slot, code, None)
            }
            ("macros", Value::Macro(i, m)) => {
                let slot = u8::try_from(*i)
                    .ok()
                    .filter(|s| *s < MACRO_SLOTS)
                    .ok_or_else(invalid)?;
                let steps = m.steps.as_deref().ok_or_else(invalid)?;
                // refuse before opening anything or writing a backup file
                let encoded = encode_macro_steps(m.repeat.unwrap_or(1).max(1), steps)?;
                if encoded.len() > MACRO_MAX_BYTES {
                    return Err(invalid());
                }
                for page in encode_macro(slot, &encoded).ok_or_else(invalid)? {
                    allowed(&page, WRITES)?;
                }
                let Some(now) = self.macro_to_replace(slot, &encoded)? else {
                    return Ok(());
                };
                if !macro_is_empty(&now) {
                    self.backup_again(&format!("macro-{:02}", slot + 1), &now)?;
                }
                let (link, _) = self.link.as_mut().expect("just read");
                let written =
                    write_macro(link, &mut self.stored, slot, m.repeat.unwrap_or(1), steps);
                written.inspect_err(|e| {
                    if e.raw_os_error().is_some() {
                        self.drop_link()
                    }
                })
            }
            ("debounce" | "layer" | "sleep_bt" | "sleep_rf" | "backlight" | "win_lock", _) => {
                // the cache may be stale (a failed refresh, a change on the board), and a
                // sleep or options write re-sends the settings it shares a frame with
                let state = self.fresh_setting(control)?;
                if unchanged_setting(&state, control, value)
                    || unchanged_toggle(&state, control, value)
                {
                    return Ok(());
                }
                let report = encode_change(&state, &self.host.modes, control, value)?;
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())?;
                self.remember(&report);
                Ok(())
            }
            ("effect" | "brightness" | "speed" | "direction" | "colour_mode" | "colour", _) => {
                // one frame carries all the lighting, and an Fn shortcut may have changed any of
                // it since the last read (#333)
                let state = self.fresh_led()?;
                if control == "direction" && effect != Some(state.led.mode) {
                    return Err(effect_changed(state.led.mode));
                }
                let report = encode_change(&state, &self.host.modes, control, value)?;
                if unchanged_ledparam(&state, &report) {
                    return Ok(());
                }
                let (link, _) = self.link()?;
                link.write(&report).inspect_err(|_| self.drop_link())?;
                self.remember(&report);
                Ok(())
            }
            _ => Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests {
    mod animation;
    mod macros;
    mod pictures;

    use super::*;

    fn hex(s: &str) -> Report {
        let mut r = [0u8; REPORT_LEN];
        for (i, b) in (0..s.len()).step_by(2).enumerate() {
            r[i] = u8::from_str_radix(&s[b..b + 2], 16).unwrap();
        }
        r
    }

    #[test]
    fn get_packets_match_the_bytes_sent_to_the_board() {
        assert_eq!(
            &packet(op::GET_LEDPARAM, &[])[..9],
            &[0x87, 0, 0, 0, 0, 0, 0, 0x78, 0]
        );
        assert_eq!(
            &packet(op::IDENTIFY, &[])[..8],
            &[0x8F, 0, 0, 0, 0, 0, 0, 0x70]
        );
        // keymap page 3 of profile 0
        assert_eq!(
            &packet(op::GET_KEYMATRIX, &[0, 3])[..8],
            &[0x89, 0, 3, 0, 0, 0, 0, 0x73]
        );
    }

    // Replies captured from the board on 2026-12-21.
    #[test]
    fn decodes_identify_and_revision() {
        assert_eq!(decode_identify(&hex("8f9e060000000070")), Some(DEVICE_ID));
        assert_eq!(
            decode_revision(&hex("801301000000007f")).as_deref(),
            Some("1.13")
        );
        assert_eq!(
            decode_identify(&hex("8701020402b4b4b4")),
            None,
            "stale reply"
        );
    }

    #[test]
    fn ledparam_round_trip() {
        let p = decode_ledparam(&hex("8701020402b4b4b4")).unwrap();
        assert_eq!(
            p,
            LedParam {
                mode: 1,
                speed: 2,
                brightness: 4,
                flags: 2,
                rgb: [0xb4; 3]
            }
        );
        let r = encode_ledparam(&p).unwrap();
        assert_eq!(&r[..10], &[0x07, 1, 2, 4, 2, 0xb4, 0xb4, 0xb4, 0xD3, 0]);
        assert!(r[10..].iter().all(|b| *b == 0));
    }

    #[test]
    fn ledparam_refuses_out_of_range_fields() {
        let ok = LedParam {
            mode: 1,
            speed: 1,
            brightness: 4,
            flags: 7,
            rgb: [0; 3],
        };
        assert!(encode_ledparam(&ok).is_some());
        for bad in [
            LedParam {
                mode: MAX_MODE + 1,
                ..ok
            },
            LedParam { speed: 6, ..ok },
            LedParam {
                brightness: 5,
                ..ok
            },
        ] {
            assert_eq!(encode_ledparam(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn userpic_pages() {
        let mut colors = [[0u8; 3]; 128];
        colors[0] = [1, 2, 3];
        colors[127] = [4, 5, 6];
        let pages = encode_userpic(&colors);
        assert_eq!(pages.len(), 7);
        assert_eq!(
            &pages[0][..11],
            &[0x0C, 0, 0x80, 0x01, 0, 0, 0, 0x72, 1, 2, 3]
        );
        // last page: 384 - 6 * 56 = 48 bytes, slot 127 ends the data
        assert_eq!(&pages[6][..8], &[0x0C, 0, 0x80, 0x01, 6, 0, 0, 0x6C]);
        assert_eq!(&pages[6][8 + 45..8 + 48], &[4, 5, 6]);
        assert!(pages[6][8 + 48..].iter().all(|b| *b == 0));
    }

    #[test]
    fn keymap_decodes_column_major_slots() {
        // First page of profile 0's base layer, as read from the board.
        let mut pages = vec![hex(concat!(
            "000029000000350000002b00000039000000e1000000e00000003a0000001e00",
            "0000140000000400000000000000000000003b0000001f0000001a0000001600"
        ))];
        pages.resize(8, [0; REPORT_LEN]);
        let map = decode_keymap(&pages).unwrap();
        assert_eq!(map[0], [0, 0, 0x29, 0]); // Esc, column 0 row 0
        assert_eq!(map[5], [0, 0, 0xE0, 0]); // LCtrl, column 0 row 5
        assert_eq!(map[6], [0, 0, 0x3A, 0]); // F1, column 1 row 0
        assert!(decode_keymap(&pages[..7]).is_none());
    }

    #[test]
    fn key_table_is_81_keys_on_distinct_slots() {
        assert_eq!(KEYS.len(), 81);
        let mut slots: Vec<u8> = KEYS.iter().map(|k| k.led_index).collect();
        slots.sort();
        slots.dedup();
        assert_eq!(slots.len(), 81);
        assert!(
            slots
                .iter()
                .all(|s| (*s as usize) < 128 && ![53, 90, 91].contains(s))
        );
    }

    /// Replays captured replies; records every transfer with the fake clock's time.
    struct Fake {
        replies: Vec<Report>,
        log: Vec<(Duration, char, u8)>,
        /// Every SET, whole.
        frames: Vec<Report>,
        /// With no reply left, a 0x87 read answers with the last 0x07 written, else this; a
        /// 0x86 read with the last 0x06 written, else zeros. 0x80 answers with the firmware.
        board_led: Option<Report>,
        now: Now,
    }

    thread_local! {
        /// An opcode whose SETs fail after going out, as an unplugged cable would.
        static FAIL_SET: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
        /// The cable is out: every SET fails with this system error.
        static GONE: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
        /// The fake clock's `asleep`.
        static ASLEEP: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    }

    impl Transport for Fake {
        fn gone(&self) -> bool {
            GONE.get().is_some()
        }
        fn set(&mut self, report: &Report) -> io::Result<()> {
            self.log.push((self.now.get(), 'S', report[0]));
            self.frames.push(*report);
            if let Some(error) = GONE.get() {
                return Err(io::Error::from_raw_os_error(error));
            }
            if FAIL_SET.with(|f| f.get()) == Some(report[0]) {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        }
        fn get(&mut self) -> io::Result<Report> {
            self.log.push((self.now.get(), 'G', 0));
            let asked = self.frames.last().map(|f| f[0]);
            if self.replies.is_empty() && self.board_led.is_some() && asked == Some(op::GET_REV) {
                return Ok(hex(IDENTIFY[1]));
            }
            if let (true, Some(led), Some(get @ (op::GET_LEDPARAM | op::GET_KBOPTION))) =
                (self.replies.is_empty(), self.board_led, asked)
            {
                // a board that keeps its state: a read answers with the last write
                let mut r = if get == led[0] { led } else { packet(get, &[]) };
                if let Some(f) = self.frames.iter().rev().find(|f| f[0] == get & 0x7F) {
                    r[1..8].copy_from_slice(&f[1..8]);
                }
                return Ok(r);
            }
            if self.replies.is_empty() {
                return Err(io::Error::other(
                    "the simulated keyboard has no more replies",
                ));
            }
            Ok(self.replies.remove(0))
        }
    }

    #[derive(Clone)]
    struct FakeClock(Now);

    /// A shared fake time, `Send` so a simulated device can be a `Device`.
    #[derive(Clone, Default)]
    struct Now(std::sync::Arc<std::sync::Mutex<Duration>>);

    impl Now {
        fn get(&self) -> Duration {
            *self.0.lock().unwrap()
        }
        fn set(&self, d: Duration) {
            *self.0.lock().unwrap() = d
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0.get()
        }
        fn sleep(&mut self, d: Duration) {
            self.0.set(self.0.get() + d)
        }
        fn asleep(&self) -> Duration {
            ASLEEP.with(|a| a.get())
        }
    }

    fn write_key_slot<T: Transport, C: Clock>(
        link: &mut Link<T, C>,
        stored: &mut Stored,
        layer: Layer,
        slot: u8,
        code: [u8; 4],
    ) -> io::Result<()> {
        write_key_slot_then(link, stored, layer, slot, code, || {})
    }

    fn link(replies: &[&str]) -> Link<Fake, FakeClock> {
        let now = Now::default();
        let fake = Fake {
            replies: replies.iter().map(|r| hex(r)).collect(),
            log: vec![],
            frames: vec![],
            board_led: None,
            now: now.clone(),
        };
        Link::new(fake, FakeClock(now))
    }

    fn sent(link: &Link<Fake, FakeClock>) -> Vec<u8> {
        link.transport
            .log
            .iter()
            .filter(|e| e.1 == 'S')
            .map(|e| e.2)
            .collect()
    }

    // Replies captured from the board on 2026-12-21.
    const IDENTIFY: [&str; 2] = ["8f9e060000000070", "801301000000007f"];
    const PASS: [&str; 12] = [
        "8701020402b4b4b4",
        "8600000000000079",
        // all off is equal to the request, so it's asked again after another read
        "801301000000007f",
        "8600000000000079",
        "910001000000006e",
        "927800780090069006",
        "9701000000000068",
        "9d00000000000000",
        "840001000000007b",
        "850000000000007a",
        // key layer 1 is equal to the request, too
        "801301000000007f",
        "850000000000007a",
    ];

    fn captured_state() -> State {
        read_state(&mut link(&PASS)).unwrap()
    }

    #[test]
    fn scene_plans_stay_small_and_rainbow_is_exact() {
        let scenes = [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ];
        for sc in &scenes {
            let plan = scene_plan(sc);
            // at least one POST_SET per change, so the keyboard goes after the board (#198)
            assert!(plan.cost >= POST_SET * plan.changes.len() as u32, "{sc:?}");
            assert!(
                !plan.changes.is_empty() && plan.changes.len() <= 4,
                "{sc:?}"
            );
        }
        // Rainbow: Wave with the Rainbow colour at wire speed 2, seen moving live; exact
        let plan = scene_plan(&Scene::Rainbow);
        assert_eq!(plan.fit, crate::model::Fit::Exact);
        let rainbow = plan.changes;
        assert_eq!(rainbow[1], ("effect".into(), Value::Index(3)));
        assert_eq!(EFFECTS[3], (4, "Wave"));
        assert_eq!(rainbow[2], ("colour_mode".into(), Value::Index(RAINBOW)));
        assert_eq!(rainbow[3], ("speed".into(), Value::Number(2.0)));
    }

    /// The frames each scene sends from Static, Spectrum cycle, Wave and the per-key picture (at
    /// wire speed 2), and Rainbow from a slow inherited speed, byte for byte, on a board that
    /// keeps its lighting. (From the picture, the colour is the code's FA FF FA.)
    /// A step whose frame the board already holds is read fresh and skipped. On main before
    /// #234 these ended on the old effect.
    #[test]
    fn scene_frames_are_pinned() {
        let run = |start: u8, speed: u8, scene: &Scene| -> Vec<String> {
            let mut dev = sim(&[]);
            dev.link().unwrap();
            let board = hex(&format!("87{start:02x}{speed:02x}0402b4b4b4"));
            dev.link.as_mut().unwrap().0.transport.board_led = Some(board);
            let st = dev.state.as_mut().unwrap();
            (st.led.mode, st.led.speed) = (start, speed);
            let plan = scene_plan(scene);
            crate::scene::run(&mut dev, &plan).unwrap();
            let frames = &dev.link.as_ref().unwrap().0.transport.frames;
            let sets = frames.iter().filter(|f| f[0] & 0x80 == 0);
            let hex9 = |f: &Report| f[..9].iter().map(|b| format!("{b:02x}")).collect();
            sets.map(hex9).collect()
        };
        let (red, blue) = ([255, 0, 0], [0, 0, 255]);
        let want: [(u8, u8, Scene, &[&str]); 14] = [
            (1, 2, Scene::Off, &["06001000000000e900"]),
            (1, 2, Scene::Static([1, 2, 3]), &["0701020407010203e4"]),
            (
                1,
                2,
                Scene::Rainbow,
                &["0704020402b4b4b4d0", "0704020408b4b4b4ca"],
            ),
            (
                1,
                2,
                Scene::TwoColour(red, blue),
                &["0702020402b4b4b4d2", "0702020407ff0000ea"],
            ),
            (
                3,
                2,
                Scene::Static([1, 2, 3]),
                &["0701020408b4b4b4cd", "0701020407010203e4"],
            ),
            (3, 2, Scene::Rainbow, &["0704020408b4b4b4ca"]),
            (
                3,
                2,
                Scene::TwoColour(red, blue),
                &["0702020408b4b4b4cc", "0702020407ff0000ea"],
            ),
            (
                4,
                2,
                Scene::Static([1, 2, 3]),
                &["0701020402b4b4b4d3", "0701020407010203e4"],
            ),
            (4, 2, Scene::Rainbow, &["0704020408b4b4b4ca"]),
            (
                4,
                2,
                Scene::TwoColour(red, blue),
                &["0702020402b4b4b4d2", "0702020407ff0000ea"],
            ),
            (
                13,
                2,
                Scene::Static([1, 2, 3]),
                &["0701020408fafffaf6", "0701020407010203e4"],
            ),
            (13, 2, Scene::Rainbow, &["0704020408fafffaf3"]),
            (
                13,
                2,
                Scene::TwoColour(red, blue),
                &["0702020408fafffaf5", "0702020407ff0000ea"],
            ),
            (
                1,
                4,
                Scene::Rainbow,
                &[
                    "0704040402b4b4b4ce",
                    "0704040408b4b4b4c8",
                    "0704020408b4b4b4ca",
                ],
            ),
        ];
        for (start, speed, scene, frames) in want {
            assert_eq!(
                run(start, speed, &scene),
                frames,
                "{scene:?} from {start}/{speed}"
            );
        }
    }

    /// #234: every scene, from several starting effects, ends on its planned effect: each SET
    /// that lands updates the cached state, so a later change doesn't re-send the old effect.
    #[test]
    fn every_scene_ends_on_its_planned_effect_from_any_effect() {
        let scenes = [
            (Scene::Static([1, 2, 3]), 1),
            (Scene::Rainbow, 4),
            (Scene::TwoColour([255, 0, 0], [0, 0, 255]), 2),
        ];
        for start in [1u8, 2, 3, 4, 13] {
            for (scene, want) in &scenes {
                // a planned frame equal to the cache is read fresh first, from a board that
                // keeps what was last written
                let mut dev = sim(&[]);
                dev.link().unwrap();
                let board = hex(&format!("87{start:02x}020402b4b4b4"));
                dev.link.as_mut().unwrap().0.transport.board_led = Some(board);
                let st = dev.state.as_mut().unwrap();
                st.led.mode = start;
                st.led.speed = 2;
                let plan = scene_plan(scene);
                crate::scene::run(&mut dev, &plan)
                    .unwrap_or_else(|(i, e)| panic!("{scene:?} from {start}: change {i}: {e}"));
                let frames = &dev.link.as_ref().unwrap().0.transport.frames;
                let last = frames
                    .iter()
                    .rev()
                    .find(|f| f[0] == op::SET_LEDPARAM)
                    .expect("a lighting SET");
                assert_eq!(last[1], *want, "{scene:?} from effect {start}: {last:02x?}");
                if *scene == Scene::Rainbow {
                    assert_eq!(last[4] & 0x0F, RAINBOW as u8, "rainbow colour");
                }
                if let Scene::TwoColour(a, _) = scene {
                    assert_eq!(last[5..8], a[..], "the first colour");
                }
            }
        }
    }

    /// The opcodes written and the last options and lighting frames, after `changes` on a board
    /// with `replies` left, then keeping what it's sent.
    fn after(replies: &[&str], changes: &[(&str, Value)]) -> (Vec<u8>, Ak820Max<Fake, FakeClock>) {
        let mut dev = sim(replies);
        dev.link().unwrap();
        dev.link.as_mut().unwrap().0.transport.board_led = Some(hex(PASS[0]));
        dev.host.modes[1] = Some(captured_state().led); // as a refresh keeps it
        for (id, v) in changes {
            dev.set(id, v).unwrap_or_else(|e| panic!("{id}: {e}"));
        }
        (sim_sets(&dev), dev)
    }

    fn last_set(dev: &Ak820Max<Fake, FakeClock>, opcode: u8) -> [u8; 7] {
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let f = frames.iter().rev().find(|f| f[0] == opcode).unwrap();
        f[..7].try_into().unwrap()
    }

    /// #333: one frame carries the backlight and Win lock, and one all the lighting. What was
    /// changed with the Fn keys since the last read (`captured_state`: static, speed 2,
    /// brightness 4, no options) stays, with one change or several in a row.
    #[test]
    fn changes_made_on_the_keyboard_stay() {
        let red = Value::Color([255, 0, 0]);
        // Fn+Win: Win lock on
        let win = "8600010000000078";
        let (sets, dev) = after(&[win], &[("backlight", Value::Bool(false))]);
        assert_eq!(sets, [op::SET_KBOPTION]);
        assert_eq!(last_set(&dev, op::SET_KBOPTION), [6, 0, 0x11, 0, 0, 0, 0]);
        // Wave at speed 3 (wire 1) and brightness 1
        let wave = "8704010108b4b4b4";
        let (_, dev) = after(&[wave], &[("colour", red.clone())]);
        assert_eq!(last_set(&dev, op::SET_LEDPARAM), [7, 4, 1, 1, 7, 255, 0]);
        let queue = [("colour", red), ("brightness", Value::Number(3.0))];
        let (sets, dev) = after(&[wave], &queue);
        assert_eq!(sets, [op::SET_LEDPARAM; 2]);
        assert_eq!(last_set(&dev, op::SET_LEDPARAM), [7, 4, 1, 3, 7, 255, 0]);
        // stored picture 2
        let (_, dev) = after(&[PICTURE_2], &[("brightness", Value::Number(2.0))]);
        assert_eq!(last_set(&dev, op::SET_LEDPARAM)[1..5], [13, 2, 2, 0x10]);
        // brightness 1 on Static, which Static has when it comes back from Wave
        let queue = [("effect", Value::Index(3)), ("effect", Value::Index(0))];
        let (_, dev) = after(&["8701020102b4b4b4"], &queue);
        assert_eq!(last_set(&dev, op::SET_LEDPARAM)[1..4], [1, 2, 1]);
    }

    /// The same after a replug: the first write on the new link starts from a read there.
    #[test]
    fn changes_made_before_a_replug_stay() {
        let links = vec![
            Some(vec![]),
            Some(vec!["8600010000000078"]), // Win lock on
            Some(vec!["8704010108b4b4b4"]), // Wave, brightness 1
        ];
        let mut dev = sim_reopening(links);
        dev.link().unwrap();
        dev.drop_link();
        dev.set("backlight", &Value::Bool(false)).unwrap();
        assert_eq!(last_set(&dev, op::SET_KBOPTION), [6, 0, 0x11, 0, 0, 0, 0]);
        dev.drop_link();
        dev.set("colour", &Value::Color([255, 0, 0])).unwrap();
        assert_eq!(last_set(&dev, op::SET_LEDPARAM), [7, 4, 1, 1, 7, 255, 0]);
    }

    /// #344: the backlight was off already, and the keyboard is unplugged.
    #[test]
    fn a_scene_isnt_reported_as_shown_on_an_unplugged_keyboard() {
        let mut dev = sim_reopening(vec![]); // every open fails
        dev.state.as_mut().unwrap().options[0] |= OPT_BACKLIGHT_OFF;
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(crate::worker::Command::Scene(Scene::Off)).unwrap();
        drop(tx);
        let seen = std::cell::RefCell::new(None);
        crate::worker::run(vec![Box::new(dev)], rx, |u| {
            if let crate::worker::Update::Scene { results, .. } = u {
                *seen.borrow_mut() = Some(results);
            }
        });
        let r = seen.into_inner().unwrap().remove(0);
        assert!(r.error.is_some(), "{r:?}");
    }

    #[test]
    fn a_change_the_effect_now_shown_lacks_is_refused() {
        let mut dev = sim(&[PASS[0], WAVE]); // Static; then Wave
        let e = dev.set("speed", &Value::Number(1.0)).unwrap_err();
        assert!(e.to_string().contains("now shows Static"), "{e}");
        let e = dev.set("direction@7", &Value::Index(1)).unwrap_err();
        assert!(e.to_string().contains("now shows Wave"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        let (_, dev) = after(&[WAVE], &[("direction@4", Value::Index(1))]);
        assert_eq!(last_set(&dev, op::SET_LEDPARAM)[4], 0x10);
    }

    #[test]
    fn options_are_not_written_while_the_keyboard_is_locked() {
        let mut dev = sim(&["86008000000000f9"]); // locked since the last read
        let e = dev.set("backlight", &Value::Bool(false)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert!(sim_sets(&dev).is_empty());
    }

    /// The backlight goes by the board, not the last read: Fn+X may have switched it since.
    #[test]
    fn scenes_set_the_backlight_the_board_has() {
        let run = |options: &str, scene: Scene| {
            let mut dev = after(&[options], &[]).1;
            // the last read says the opposite
            let off = options == "8600000000000079";
            set_bit(
                &mut dev.state.as_mut().unwrap().options[0],
                OPT_BACKLIGHT_OFF,
                off,
            );
            crate::scene::run(&mut dev, &scene_plan(&scene)).unwrap();
            assert_eq!(dev.unsaved(), None, "a scene isn't an edit to lose (#447)");
            sim_sets(&dev)
        };
        let (on, off) = ("8600000000000079", "8600100000000069");
        assert_eq!(run(on, Scene::Off), [op::SET_KBOPTION]);
        assert!(run(off, Scene::Off).is_empty());
        let lit = Scene::Static([1, 1, 1]);
        assert_eq!(run(on, lit), [op::SET_LEDPARAM]);
        assert_eq!(run(off, lit), [op::SET_KBOPTION, op::SET_LEDPARAM]);
    }

    #[test]
    fn identify_and_read_pass_decode_the_capture() {
        let mut l = link(&[&IDENTIFY[..], &PASS[..]].concat());
        assert_eq!(identify(&mut l).unwrap(), "1.13");
        assert_eq!(
            read_state(&mut l).unwrap(),
            State {
                led: LedParam {
                    mode: 1,
                    speed: 2,
                    brightness: 4,
                    flags: 2,
                    rgb: [0xb4; 3]
                },
                options: [0, 0, 0],
                debounce: 1,
                sleep: [120, 120, 1680, 1680],
                auto_os: true,
                hall_preset: 0,
                report_rate: 1,
                profile: 0,
            }
        );
        assert_eq!(
            sent(&l),
            [
                0x8F, 0x80, 0x87, 0x86, 0x80, 0x86, 0x91, 0x92, 0x97, 0x9D, 0x84, 0x85, 0x80, 0x85
            ],
            "reads only"
        );
    }

    #[test]
    fn other_boards_and_stale_replies_are_refused() {
        let mut l = link(&["8f9f060000000070"]); // id 1695
        assert_eq!(
            identify(&mut l).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(sent(&l), [0x8F], "nothing after a foreign identify");

        let mut replies = PASS.to_vec();
        replies[1] = PASS[0]; // 0x86 answered with the previous reply
        assert!(read_state(&mut link(&replies)).is_err());
    }

    /// #634: it isn't a fault, nothing is sent to it, and it's asked again each time, as the
    /// keyboard on this port may be another one by then.
    #[test]
    fn another_model_is_no_broken_keyboard() {
        let mut dev = sim_reopening(vec![Some(PASS.to_vec())]);
        let mut others = 3;
        let mut ak820 = std::mem::replace(&mut dev.open, Box::new(|| unreachable!()));
        dev.open = Box::new(move || {
            if others == 0 {
                return ak820();
            }
            others -= 1;
            Ok(link(&["8f9f060000000070"]).transport) // id 1695
        });
        dev.state = None;
        let c = dev.controls().unwrap();
        let [Kind::Readout(text)] = &c.iter().map(|c| c.kind.clone()).collect::<Vec<_>>()[..]
        else {
            panic!("{c:?}")
        };
        assert!(
            text.contains("isn't supported") && text.contains("1695"),
            "{text}"
        );
        assert!(dev.scene(&Scene::Off).changes.is_empty());
        let e = dev.set("backlight", &Value::Bool(false)).unwrap_err();
        assert!(e.to_string().contains("isn't supported"), "{e}");
        assert!(dev.link.is_none());
        // #757: swapped while the page showed the AK820 MAX: refused too, and no device error
        dev.state = Some(captured_state());
        let e = dev.set("backlight", &Value::Bool(false)).unwrap_err();
        assert!(e.to_string().contains("isn't supported"), "{e}");
        assert!(is_refusal(&e));
        // the AK820 MAX is back: a scene shown before the next refresh reads first
        assert!(dev.gone());
        let c = dev.controls().unwrap();
        assert!(c.iter().any(|c| c.id == "backlight"));
        assert!(!dev.gone());
        assert!(!dev.scene(&Scene::Off).changes.is_empty());
    }

    /// #712: the picture row is "Direction" while another effect runs, and shows a newly chosen
    /// picture before its colours are here.
    #[test]
    fn the_key_colours_name_their_picture_and_apply_needs_some() {
        let state = read_state(&mut link(&PASS)).unwrap();
        let mut host = Host {
            picture_number: 1,
            ..Host::default()
        };
        let rows = |host: &Host| {
            let c = controls_for("1.13", &state, host);
            let row = |id: &str| c.iter().find(|c| c.id == id).unwrap().clone();
            (row("keys@2").label, row("keys_apply@2").enabled)
        };
        host.edits.insert(0, vec![None; 128]); // Picture 1's don't count
        assert_eq!(rows(&host), ("Key colours, Picture 2".into(), false));
        host.edits.insert(1, vec![None; 128]);
        assert!(rows(&host).1);
        host.upload_ready = false;
        assert!(!rows(&host).1);
    }

    /// #434: the app's own request, read back before the board answered, isn't an answer.
    #[test]
    fn a_request_that_comes_back_is_no_answer() {
        let read = |opcode, replies: &[Report]| {
            let mut l = link(&[]);
            l.transport.replies = replies.to_vec();
            (get(&mut l, opcode), sent(&l))
        };
        let echo = |opcode| packet(opcode, &[]);
        for opcode in [
            op::IDENTIFY,
            op::GET_REV,
            op::GET_LEDPARAM,
            op::GET_SLEEP,
            op::GET_HALL_PRESET,
        ] {
            assert!(read(opcode, &[echo(opcode)]).0.is_err(), "{opcode:#04x}");
        }
        // a debounce of 0, say: the page still opens
        for opcode in LIKE_THE_REQUEST {
            assert!(read(opcode, &[echo(opcode)]).0.is_ok(), "{opcode:#04x}");
        }
        let mut zero = PASS;
        zero[4] = "910000000000006e";
        assert_eq!(read_state(&mut link(&zero)).unwrap().debounce, 0);
        // all options off and key layer 1 look the same as the request, too; Win lock on and
        // layer 2 don't, but the first read got the request back
        let (rev, version) = (op::GET_REV, hex(IDENTIFY[1]));
        for (opcode, other) in [
            (op::GET_KBOPTION, "8600010000000078"),
            (op::GET_PROFILE, "8504000000000076"),
        ] {
            let (off, on) = (echo(opcode), hex(other));
            let (same, asked) = read(opcode, &[off, version, off]);
            assert_eq!((same.unwrap(), asked), (off, vec![opcode, rev, opcode]));
            assert_eq!(read(opcode, &[off, version, on]).0.unwrap(), on);
            // the read in between must be an answer itself
            assert!(read(opcode, &[off, echo(rev), off]).0.is_err());
            assert!(read(opcode, &[off, off, off]).0.is_err());
        }
    }

    /// #434: switching the backlight keeps Win lock when the read before it got the request back.
    #[test]
    fn a_request_that_comes_back_switches_nothing_off() {
        let replies = ["8600000000000079", IDENTIFY[1], "8600010000000078"];
        let (_, dev) = after(&replies, &[("backlight", Value::Bool(false))]);
        assert_eq!(last_set(&dev, op::SET_KBOPTION)[..5], [6, 0, 0x11, 0, 0]);
    }

    #[test]
    fn controls_decode_distinct_fields() {
        let mut state = captured_state();
        state.led = LedParam {
            mode: 4,
            speed: 0,
            brightness: 3,
            flags: 0x35,
            rgb: [1, 2, 3],
        };
        state.options = [OPT_BACKLIGHT_OFF, 0, 0];
        state.sleep = [0, 90, 1680, 60];
        let c = controls_for("1.13", &state, &Host::default());
        let kind = |id: &str| c.iter().find(|c| c.id == id).unwrap().kind.clone();
        assert_eq!(kind("backlight"), Kind::Toggle(Some(false)));
        assert_eq!(kind("win_lock"), Kind::Toggle(Some(false)));
        assert!(matches!(
            kind("effect"),
            Kind::Choice { index: Some(3), .. }
        )); // wave
        assert!(matches!(
            kind("colour_mode"),
            Kind::Choice { index: Some(5), .. }
        )); // low nibble only
        assert!(
            matches!(kind("speed"), Kind::Slider { value, max, .. } if value == 4.0 && max == 4.0)
        ); // wire 0
        assert!(matches!(kind("brightness"), Kind::Slider { value, .. } if value == 3.0));
        assert_eq!(kind("colour"), Kind::Color(Some([1, 2, 3])));
        // 0 (never) and 90 s (not whole minutes) show unknown on the light-sleep sliders
        for id in ["sleep_bt", "sleep_rf"] {
            assert!(
                matches!(kind(id), Kind::Slider { value, .. } if value.is_nan()),
                "{id}"
            );
        }
        // deep sleep is shown, never changed
        assert_eq!(kind("deep_bt"), Kind::Readout("28 min".into()));
        assert_eq!(kind("deep_rf"), Kind::Readout("1 min".into()));
        assert!(matches!(
            kind("hall_preset"),
            Kind::Choice { index: Some(0), .. }
        ));
        assert_eq!(kind("report_rate"), Kind::Readout("1000 Hz".into()));

        state.options = [OPT_WIN_LOCK, 0, 0];
        let c = controls_for("1.13", &state, &Host::default());
        let kind = |id: &str| c.iter().find(|c| c.id == id).unwrap().kind.clone();
        assert_eq!(kind("backlight"), Kind::Toggle(Some(true)));
        assert_eq!(kind("win_lock"), Kind::Toggle(Some(true)));
        let Kind::PerKey { keys, colors } = kind("keys") else {
            panic!()
        };
        assert_eq!((keys.len(), colors.len()), (81, 128));
        assert!(
            colors.iter().all(Option::is_none),
            "the picture starts unknown"
        );
    }

    #[test]
    fn colour_and_speed_follow_the_mode() {
        let led = |mode, flags| LedParam {
            mode,
            speed: 2,
            brightness: 4,
            flags,
            rgb: [0; 3],
        };
        assert_eq!(
            colour_index(&led(13, 0x10)),
            None,
            "picture mode: the nibble is the picture"
        );
        assert_eq!(
            colour_index(&led(3, 0x07)),
            None,
            "spectrum cycle has no colour"
        );
        assert_eq!(colour_index(&led(20, 0x00)), Some(RAINBOW));
        assert_eq!(colour_index(&led(22, 0x04)), Some(CUSTOM));
        assert_eq!(colour_index(&led(22, 0x07)), None);
        assert_eq!(colour_index(&led(1, 0x0B)), None);
        assert!(speed_from_wire(5).is_nan());
        assert_eq!(speed_from_wire(2), 2.0);
    }

    #[test]
    fn changes_encode_to_exact_bytes() {
        let state = captured_state();
        let enc = |c, v| encode_change(&state, &[], c, &v);
        // brightness 3, everything else as read: 07 01 02 03 02 b4 b4 b4, Bit8 checksum
        assert_eq!(
            &enc("brightness", Value::Number(3.0)).unwrap()[..10],
            &[7, 1, 2, 3, 2, 0xb4, 0xb4, 0xb4, 0xD4, 0]
        );
        assert!(
            enc("speed", Value::Number(3.0)).is_err(),
            "static has no speed"
        );
        let breathing = State {
            led: LedParam {
                mode: 2,
                ..state.led
            },
            ..state.clone()
        };
        let speed = |v| encode_change(&breathing, &[], "speed", &Value::Number(v));
        assert_eq!(&speed(3.0).unwrap()[..3], &[7, 2, 1]);
        // the vendor range: speed 4 is wire 0; wire 5 (another family's scale) is never sent
        assert_eq!(&speed(4.0).unwrap()[..3], &[7, 2, 0]);
        assert!(speed(5.0).is_err() && speed(2.5).is_err());
        // the board's own wire 5, outside the control's range, passes through other changes
        let fast = State {
            led: LedParam {
                speed: 5,
                ..state.led
            },
            ..state.clone()
        };
        assert_eq!(
            &encode_change(&fast, &[], "brightness", &Value::Number(3.0)).unwrap()[..4],
            &[7, 1, 5, 3]
        );
        assert_eq!(
            &enc("colour", Value::Color([0xFF; 3])).unwrap()[..8],
            &[7, 1, 2, 4, 7, 0xFA, 0xFF, 0xFA]
        );
        assert_eq!(
            &enc("colour_mode", Value::Index(RAINBOW)).unwrap()[..5],
            &[7, 1, 2, 4, 8]
        );
        assert_eq!(
            &enc("effect", Value::Index(12)).unwrap()[..8],
            &[7, 13, 2, 4, 0, 0, 0xC8, 0xC8]
        );
        assert!(enc("effect", Value::Index(EFFECTS.len())).is_err());
        // options: read-modify-write of bytes 2..=4, Bit7
        assert_eq!(
            &enc("backlight", Value::Bool(false)).unwrap()[..8],
            &[6, 0, 0x10, 0, 0, 0, 0, 0xE9]
        );
        assert_eq!(
            &enc("win_lock", Value::Bool(true)).unwrap()[..8],
            &[6, 0, 0x01, 0, 0, 0, 0, 0xF8]
        );
        assert!(unchanged_toggle(&state, "backlight", &Value::Bool(true)));
        assert!(unchanged_toggle(&state, "win_lock", &Value::Bool(false)));
        assert!(!unchanged_toggle(&state, "win_lock", &Value::Bool(true)));
        assert!(!unchanged_toggle(&state, "brightness", &Value::Number(4.0)));
        let layer2 = State {
            profile: 4,
            ..state.clone()
        };
        // the options are global: Win lock goes out on key layer 2 as on layer 1
        assert_eq!(
            encode_change(&layer2, &[], "win_lock", &Value::Bool(true)).unwrap(),
            encode_change(&state, &[], "win_lock", &Value::Bool(true)).unwrap()
        );
        assert!(
            encode_change(&layer2, &[], "brightness", &Value::Number(3.0)).is_ok(),
            "lighting has no layer"
        );
        let locked = State {
            options: [OPT_KEYBOARD_LOCK, 0, 0],
            ..state.clone()
        };
        assert!(encode_change(&locked, &[], "win_lock", &Value::Bool(true)).is_err());
        // debounce, layer and sleep: 11 00 vv / 05 ll / 12 … with four u16 at 8..16, Bit7
        assert_eq!(
            &enc("debounce", Value::Number(2.0)).unwrap()[..8],
            &[0x11, 0, 2, 0, 0, 0, 0, 0xEC]
        );
        assert!(
            enc("debounce", Value::Number(11.0)).is_err()
                && enc("debounce", Value::Number(1.5)).is_err()
        );
        assert_eq!(
            &enc("layer", Value::Index(1)).unwrap()[..8],
            &[0x05, 4, 0, 0, 0, 0, 0, 0xF6]
        );
        assert_eq!(
            &enc("layer", Value::Index(0)).unwrap()[..8],
            &[0x05, 0, 0, 0, 0, 0, 0, 0xFA]
        );
        let sleep = enc("sleep_bt", Value::Number(3.0)).unwrap();
        assert_eq!(
            &sleep[..16],
            &hex("12000000000000ed b400 7800 9006 9006"
                .replace(' ', "")
                .as_str())[..16]
        );
        assert!(
            enc("deep_rf", Value::Number(5.0)).is_err(),
            "deep sleep is 10..=60 min"
        );
        assert!(enc("sleep_rf", Value::Number(61.0)).is_err());
    }

    #[test]
    fn leaving_picture_mode_does_not_carry_its_flags() {
        let state = captured_state();
        let picture = State {
            led: LedParam {
                mode: 13,
                speed: 2,
                brightness: 4,
                flags: 0x00,
                rgb: [0, 0xC8, 0xC8],
            },
            ..state.clone()
        };
        // Static never read: rainbow, not flags 0 (red), and no picture cyan
        let r = encode_change(&picture, &[], "effect", &Value::Index(0)).unwrap();
        assert_eq!(&r[..8], &[7, 1, 2, 4, RAINBOW as u8, 0xFA, 0xFF, 0xFA]);
        // Static read before: its own settings come back exactly
        let mut modes = vec![None; 32];
        modes[1] = Some(state.led);
        let r = encode_change(&picture, &modes, "effect", &Value::Index(0)).unwrap();
        assert_eq!(&r[..9], &[7, 1, 2, 4, 2, 0xb4, 0xb4, 0xb4, 0xD3]);
        // picture mode read before on picture 2: it stays picture 2
        let mut pics = vec![None; 32];
        pics[13] = Some(LedParam {
            mode: 13,
            speed: 2,
            brightness: 4,
            flags: 0x10,
            rgb: [0, 0xC8, 0xC8],
        });
        let r = encode_change(&state, &pics, "effect", &Value::Index(12)).unwrap();
        assert_eq!(&r[..8], &[7, 13, 2, 4, 0x10, 0, 0xC8, 0xC8]);
        // a wave's direction option doesn't leak into a fresh effect
        let wave = State {
            led: LedParam {
                mode: 4,
                flags: 0x35,
                ..state.led
            },
            ..state.clone()
        };
        let r = encode_change(&wave, &[], "effect", &Value::Index(1)).unwrap();
        assert_eq!(r[4], 0x05);
        for c in ["colour", "colour_mode"] {
            let v = if c == "colour" {
                Value::Color([1, 2, 3])
            } else {
                Value::Index(1)
            };
            assert!(
                encode_change(&picture, &[], c, &v).is_err(),
                "{c} in picture mode"
            );
        }
        let c = controls_for("1.13", &picture, &Host::default());
        let enabled = |id: &str| c.iter().find(|c| c.id == id).unwrap().enabled;
        assert!(
            !enabled("speed")
                && !enabled("colour")
                && !enabled("colour_mode")
                && enabled("brightness")
        );
    }

    #[test]
    fn direction_writes_the_option_nibble() {
        let state = captured_state();
        let wave = State {
            led: LedParam {
                mode: 4,
                flags: 0x08,
                ..state.led
            },
            ..state.clone()
        };
        // wave, leftwards: option 1 over rainbow (8); Bit8 checksum
        let r = encode_change(&wave, &[], "direction", &Value::Index(1)).unwrap();
        assert_eq!(&r[..9], &[7, 4, 2, 4, 0x18, 0xb4, 0xb4, 0xb4, 0xBA]);
        assert!(encode_change(&wave, &[], "direction", &Value::Index(4)).is_err());
        assert!(
            encode_change(&state, &[], "direction", &Value::Index(0)).is_err(),
            "static has none"
        );
        let up = State {
            led: LedParam {
                flags: 0x38,
                ..wave.led
            },
            ..wave.clone()
        };
        let c = controls_for("1.13", &up, &Host::default());
        let d = c.iter().find(|c| c.id.starts_with("direction@")).unwrap();
        assert!(
            d.enabled
                && matches!(&d.kind, Kind::Choice { options, index: Some(3) } if options.len() == 4)
        );
        let c = controls_for("1.13", &state, &Host::default());
        assert!(
            !c.iter()
                .find(|c| c.id.starts_with("direction@"))
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn preset_and_per_key_switch_writes_are_guarded_in_pure_code() {
        let state = captured_state();
        // layer 0: the preset goes out as 1D 0n 00 00, Bit7
        for n in 0..4u8 {
            let r = encode_change(&state, &[], "hall_preset", &Value::Index(n.into())).unwrap();
            assert_eq!(&r[..8], &[0x1D, n, 0, 0, 0, 0, 0, 0xE2 - n]);
        }
        assert!(encode_change(&state, &[], "hall_preset", &Value::Index(4)).is_err());
        // per-key values only in Custom: elsewhere a write would flip the board to Custom
        let refused = encode_hall_change(&state, &[None; 128], "hall_actuation", 60, 1.5);
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::Unsupported);
        let c = controls_for("1.13", &state, &Host::default());
        let at = c.iter().position(|c| c.id == "hall_preset").unwrap();
        assert_eq!(c[at + 1].id, "hall_note");
        assert!(
            HALL_PER_KEY
                .iter()
                .all(|id| !c.iter().find(|c| c.id == *id).expect(id).enabled)
        );
        // a screen reader hears why at each key; the preset itself would show it on the page
        let on = |state: &State| {
            let c = controls_for("1.13", state, &Host::default());
            let why = |id: &str| c.iter().find(|c| c.id == id).unwrap().unavailable.clone();
            HALL_PER_KEY.iter().all(|id| why(id).is_some()) && why("hall_preset").is_none()
        };
        assert!(on(&state));
        let state = State {
            hall_preset: CUSTOM_PRESET,
            ..state
        };
        let c = controls_for("1.13", &state, &Host::default());
        let note = &c.iter().find(|c| c.id == "hall_note").unwrap().kind;
        assert_eq!(note, &Kind::Readout("As last set here".into()));
        let comfort = State {
            hall_preset: 0,
            ..state.clone()
        };
        assert_eq!(
            c.len(),
            controls_for("1.13", &comfort, &Host::default()).len(),
            "same row"
        );
        assert!(
            HALL_PER_KEY
                .iter()
                .all(|id| c.iter().find(|c| c.id == *id).expect(id).enabled)
        );
        let (slot, key, r) =
            encode_hall_change(&state, &[None; 128], "hall_actuation", 60, 1.5).unwrap();
        assert_eq!(
            (slot, key.actuation, r[0], r[6]),
            (60, 14, op::SET_HALL_KEY, 60)
        );
        assert!(
            encode_hall_change(&state, &[None; 128], "hall_actuation", 53, 1.5).is_err(),
            "knob"
        );
        // layer 2 (device layer 4): the preset is refused, a per-key value goes to layer 4
        let layer2 = State {
            profile: 4,
            ..state.clone()
        };
        let preset = encode_change(&layer2, &[], "hall_preset", &Value::Index(1));
        assert_eq!(preset.unwrap_err().kind(), io::ErrorKind::Unsupported);
        let per_key = encode_hall_change(&layer2, &[None; 128], "hall_actuation", 60, 1.5);
        assert_eq!(per_key.unwrap().2[1], 4);
        let c = controls_for("1.13", &layer2, &Host::default());
        let layer = &c.iter().find(|c| c.id == "layer").unwrap().kind;
        assert!(matches!(layer, Kind::Choice { index: Some(1), .. }));
        // Win key lock, the layer choice and its two readouts in one run: one "Keys" heading
        let at = c.iter().position(|c| c.id == "win_lock").unwrap();
        let ids: Vec<_> = c[at..at + 4].iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["win_lock", "layer", "layer_keymap", "layer_settings"]);
        assert_eq!(
            c.iter()
                .filter(|c| c.group.as_deref() == Some("Keys"))
                .count(),
            4
        );
        let keymap = |host: &Host| match &controls_for("1.13", &state, host)
            .iter()
            .find(|c| c.id == "layer_keymap")
            .unwrap()
            .kind
        {
            Kind::Readout(t) => t.clone(),
            k => panic!("{k:?}"),
        };
        assert_eq!(keymap(&Host::default()), "Not loaded yet");
        assert_eq!(
            keymap(&Host {
                layers_same: Some(true),
                ..Host::default()
            }),
            "Same as Layer 1"
        );
        assert_eq!(
            keymap(&Host {
                layers_same: Some(false),
                ..Host::default()
            }),
            "Different from Layer 1"
        );
        // short enough for one readout line at 960 px
        assert!(
            c.iter()
                .filter_map(|c| match &c.kind {
                    Kind::Readout(t) => Some(t.len()),
                    _ => None,
                })
                .all(|n| n <= 52)
        );
        // how controls() fills it: unknown until both layers are loaded, then compared
        let mut stored = Stored::default();
        assert_eq!(layers_same(&stored), None);
        stored.layers[Layer::Base1.index()] = Some([[0, 0, 4, 0]; 128]);
        assert_eq!(layers_same(&stored), None);
        stored.layers[Layer::Base2.index()] = Some([[0, 0, 4, 0]; 128]);
        assert_eq!(layers_same(&stored), Some(true));
        stored.layers[Layer::Base2.index()].as_mut().unwrap()[60] = [0, 0, 5, 0];
        assert_eq!(layers_same(&stored), Some(false));
    }

    #[test]
    fn layer_0_writes_are_refused_and_greyed_on_layer_4() {
        let state = captured_state();
        assert!(layer_guard(&state, "switch settings").is_ok());
        let layer2 = State {
            profile: 4,
            ..state.clone()
        };
        let err = layer_guard(&layer2, "switch settings").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("on Layer 1 only"), "{err}");
        let c = controls_for("1.13", &layer2, &Host::default());
        let enabled = |id: &str| c.iter().find(|c| c.id == id).unwrap().enabled;
        for id in LAYER0_CONTROLS {
            assert!(!enabled(id), "{id} greyed on layer 4");
        }
        // the grid says what to do (#502)
        let why = |c: &[Control]| {
            let dks = c.iter().find(|c| c.id == "hall_dks").unwrap();
            dks.unavailable.clone().unwrap_or_default()
        };
        assert!(why(&c).contains("Layer 1"), "{}", why(&c));
        let preset = State {
            hall_preset: 0,
            ..state.clone()
        };
        let c = controls_for("1.13", &preset, &Host::default());
        assert!(why(&c).contains("Custom preset on Layer 1"), "{}", why(&c));
        assert!(
            enabled("brightness") && enabled("effect"),
            "lighting has no layer"
        );
        let custom = State {
            hall_preset: CUSTOM_PRESET,
            ..state.clone()
        };
        let c = controls_for("1.13", &custom, &Host::default());
        assert_eq!(why(&c), "");
        assert!(
            LAYER0_CONTROLS
                .iter()
                .all(|id| c.iter().find(|c| c.id == *id).expect(id).enabled)
        );
    }

    #[test]
    fn lighting_changes_that_change_nothing_are_skipped() {
        let state = captured_state(); // static, speed 2, brightness 4, preset yellow, b4b4b4
        let same = |c: &str, v: Value| {
            unchanged_ledparam(&state, &encode_change(&state, &[], c, &v).unwrap())
        };
        assert!(same("brightness", Value::Number(4.0)));
        assert!(same("colour_mode", Value::Index(2)));
        assert!(
            same("effect", Value::Index(0)),
            "re-selecting the current effect"
        );
        assert!(!same("brightness", Value::Number(3.0)));
        assert!(!same("colour_mode", Value::Index(RAINBOW)));
        assert!(!same("effect", Value::Index(1)));
        // white is stored as FA FF FA, so picking white again is unchanged too
        let white = State {
            led: LedParam {
                flags: 7,
                rgb: [0xFA, 0xFF, 0xFA],
                ..state.led
            },
            ..state.clone()
        };
        assert!(unchanged_ledparam(
            &white,
            &encode_change(&white, &[], "colour", &Value::Color([0xFF; 3])).unwrap()
        ));
        // only lighting frames: an options frame is never "unchanged" here
        let opt = encode_change(&state, &[], "win_lock", &Value::Bool(true)).unwrap();
        assert!(!unchanged_ledparam(&state, &opt));
    }

    /// A simulated keyboard behind a real `Ak820Max`, with the state of the 2026-12-21 pass.
    fn sim(replies: &[&str]) -> Ak820Max<Fake, FakeClock> {
        let now = Now::default();
        let mut all: Vec<&str> = IDENTIFY.to_vec();
        all.extend_from_slice(replies);
        let fake = Fake {
            replies: all.iter().map(|r| hex(r)).collect(),
            log: vec![],
            frames: vec![],
            board_led: None,
            now: now.clone(),
        };
        let mut once = Some(fake);
        let open = Box::new(move || once.take().ok_or_else(|| io::Error::other("reopened")));
        let mut dev = Ak820Max::new("sim".into(), open, FakeClock(now));
        dev.state = Some(captured_state());
        dev.reset_root = scratch_root(); // never the user's data folder
        // its own marks, so tests running at once can't see each other's key modes
        static SIMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SIMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        dev.modes_key = format!("sim-{n}");
        dev.marks = load_marks(&dev.modes_key);
        dev.values = load_values(&dev.modes_key, 0);
        dev
    }

    /// The backups in order, and removes them.
    fn backups(dir: std::path::PathBuf) -> Vec<(String, Vec<u8>)> {
        let mut all: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| {
                let name = e.file_name().into_string().unwrap();
                (name, std::fs::read(e.path()).unwrap())
            })
            .collect();
        all.sort_by_key(|(name, _)| (name.len(), name.clone()));
        std::fs::remove_dir_all(dir).unwrap();
        all
    }

    fn sim_sets(dev: &Ak820Max<Fake, FakeClock>) -> Vec<u8> {
        sent(&dev.link.as_ref().expect("link open").0)
            .into_iter()
            .filter(|op| op & 0x80 == 0)
            .collect()
    }

    #[test]
    fn per_key_switch_writes_read_the_preset_fresh_and_need_custom() {
        // fresh 0x85 layer 0, 0x9D Comfort: refused, nothing sent
        let mut dev = sim(&["8500", "9d00"]);
        let r = dev.set("hall_actuation", &Value::KeyValue(60, 1.5));
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::Unsupported);
        assert!(sim_sets(&dev).is_empty());
        // the board is in Custom although the cache says Comfort: the record goes out
        let mut dev = sim(&["8500", "9d03"]);
        dev.set("hall_actuation", &Value::KeyValue(60, 1.5))
            .unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY]);
    }

    /// `sim` with the board and the page on key layer 2.
    fn sim_layer2(replies: &[&str]) -> Ak820Max<Fake, FakeClock> {
        let mut dev = sim(replies);
        dev.state = Some(State {
            profile: 4,
            hall_preset: CUSTOM_PRESET,
            ..captured_state()
        });
        dev
    }

    #[test]
    fn layer_4_records_are_normal_or_rapid_trigger_only() {
        for mode in MODE_BYTES {
            let key = HallKey {
                mode,
                dks_maps: DKS_SEED,
                ..HALL_DEFAULT
            };
            let plain = mode & 0x7F == 0;
            assert!(encode_hall_key(0, 60, &key).is_some(), "{mode:#04x}");
            assert_eq!(
                encode_hall_key(4, 60, &key).is_some(),
                plain,
                "{mode:#04x} on layer 4"
            );
            for layer in [1, 2, 3, 5, 6, 7] {
                assert!(encode_hall_key(layer, 60, &key).is_none(), "layer {layer}");
            }
        }
    }

    #[test]
    fn layer_2_switch_values_have_their_own_cache() {
        // layer 1 knows other values for F10, in DKS: none of them may reach layer 2's record
        let one = HallKey {
            mode: DKS,
            actuation: 5,
            rt_press: 9,
            dks_maps: DKS_SEED,
            ..HALL_DEFAULT
        };
        let mut dev = sim_layer2(&["8504", "9d03", "8504", "9d03", "8504", "9d03"]);
        dev.host.hall[60] = Some(one);
        let mark = Mark {
            mode: DKS,
            landed: true,
        };
        dev.mark(60, mark).unwrap();
        dev.set("hall2_actuation", &Value::KeyValue(60, 3.5))
            .unwrap();
        dev.set("hall2_mode", &Value::KeyValue(60, 1.0)).unwrap();
        dev.set("hall2_mode", &Value::KeyValue(60, 0.0)).unwrap();
        // each record keeps what the one before set on layer 2
        let records: Vec<_> = dev.link.as_ref().unwrap().0.transport.frames[..]
            .iter()
            .filter(|f| f[0] == op::SET_HALL_KEY)
            .map(|f| (f[1], f[3], f[4], f[9]))
            .collect();
        assert_eq!(records, [(4, 0, 34, 2), (4, 0x80, 34, 2), (4, 0, 34, 2)]);
        assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY; 3], "no binding writes");
        assert_eq!(dev.host.hall[60], Some(one), "layer 1's values stay");
        assert_eq!(
            load_marks(&dev.modes_key).unwrap()[60],
            mark,
            "and its mark"
        );
        assert_eq!(dev.host.hall2[60].unwrap().actuation, 34);
        // the page shows the active layer's values and modes
        let shown = |profile| {
            let state = State {
                profile,
                hall_preset: CUSTOM_PRESET,
                ..captured_state()
            };
            let c = controls_for("1.13", &state, &dev.host);
            let find = |id: &str| match &c.iter().find(|c| c.id == id).unwrap().kind {
                Kind::PerKeyValue {
                    values, options, ..
                } => (values[60], options.len()),
                k => panic!("{k:?}"),
            };
            let hall = if profile == 0 { "hall" } else { "hall2" };
            (
                find(&format!("{hall}_actuation")).0,
                find(&format!("{hall}_mode")),
            )
        };
        assert_eq!(shown(0), (0.6, (5.0, 6)));
        assert_eq!(shown(4), (3.5, (0.0, 2)));
        let _ = dev.mark(60, Mark::default());
    }

    /// Several keys arrive as one command each, and after each the worker reads the board, so the
    /// last read soon follows a layer switch the page hadn't shown (r4's find on #320).
    #[test]
    fn a_switch_value_never_lands_on_the_layer_not_shown() {
        // the page's layer, then the board's at each key's write: from the start, or midway
        for (id, boards, says) in [
            ("hall_actuation", [4, 4, 4], "on key layer 2"),
            ("hall2_actuation", [0, 0, 0], "on key layer 1"),
            ("hall_actuation", [0, 4, 4], "on key layer 2"),
            ("hall2_actuation", [4, 0, 0], "on key layer 1"),
            // back again: the last key still lands on its own layer
            ("hall_actuation", [0, 4, 0], "on key layer 2"),
        ] {
            let shown = if id == "hall_actuation" { 0 } else { 4 };
            let mut landed = Vec::new();
            let mut dev = sim_layer2(&[]);
            dev.state.as_mut().unwrap().profile = shown;
            dev.link().unwrap();
            for (slot, board) in [60u8, 61, 62].into_iter().zip(boards) {
                let replies = [format!("85{board:02x}"), "9d03".into()];
                dev.link.as_mut().unwrap().0.transport.replies =
                    replies.iter().map(|r| hex(r)).collect();
                let r = dev.set(id, &Value::KeyValue(slot.into(), 3.5));
                if board == shown {
                    r.unwrap();
                    landed.push((shown, slot));
                } else {
                    let e = r.unwrap_err();
                    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
                    assert!(e.to_string().contains(says), "{e}");
                    assert!(is_refusal(&e));
                }
                // the worker's read after the command
                dev.state.as_mut().unwrap().profile = board;
            }
            let sent: Vec<_> = dev.link.as_ref().unwrap().0.transport.frames[..]
                .iter()
                .filter(|f| f[0] == op::SET_HALL_KEY)
                .map(|f| (f[1], f[6]))
                .collect();
            assert_eq!(sent, landed, "{id} with the board on {boards:?}");
            for slot in [60u8, 61, 62] {
                let known = |hall: &[Option<HallKey>]| hall[usize::from(slot)].is_some();
                let on = |layer| landed.contains(&(layer, slot));
                assert_eq!(
                    (known(&dev.host.hall), known(&dev.host.hall2)),
                    (on(0), on(4))
                );
            }
        }
    }

    #[test]
    fn layer_2_refuses_key_modes_and_needs_custom() {
        for (control, v) in [
            ("hall2_mode", 2.0),
            ("hall2_mode", 3.0),
            ("hall2_mode", 4.0),
            ("hall2_mode", 5.0),
            ("hall2_mt_time", 200.0),
            ("hall2_dks_start", 1.0),
        ] {
            let mut dev = sim_layer2(&["8504", "9d03"]);
            let e = dev.set(control, &Value::KeyValue(60, v)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{control} {v}");
            assert!(sim_sets(&dev).is_empty(), "{control} {v}");
        }
        let mut dev = sim_layer2(&["8504", "9d00"]); // Comfort
        assert!(
            dev.set("hall2_actuation", &Value::KeyValue(60, 3.5))
                .is_err()
        );
        assert!(sim_sets(&dev).is_empty());
    }

    #[test]
    fn a_failed_layer_2_record_leaves_its_key_unknown() {
        let mut dev = sim_layer2(&["8504", "9d03"]);
        dev.host.hall[60] = Some(HALL_DEFAULT);
        dev.host.hall2[60] = Some(HALL_DEFAULT);
        FAIL_SET.with(|f| f.set(Some(op::SET_HALL_KEY)));
        let r = dev.set("hall2_actuation", &Value::KeyValue(60, 3.5));
        FAIL_SET.with(|f| f.set(None));
        assert!(r.is_err());
        assert_eq!(
            (dev.host.hall[60], dev.host.hall2[60]),
            (Some(HALL_DEFAULT), None)
        );
    }

    /// The frames of #285's live check.
    fn layer2_frame(step: &str) -> Option<Report> {
        match step {
            // F10 on key layer 2 triggers at 3.5 mm only
            "deep" => encode_hall_key(
                4,
                60,
                &HallKey {
                    actuation: 34,
                    ..HALL_DEFAULT
                },
            ),
            "restore" => encode_hall_key(4, 60, &HALL_DEFAULT),
            _ => None,
        }
    }

    #[test]
    fn layer2_frames_are_the_reviewed_bytes() {
        for (step, bytes) in [
            (
                "deep",
                "1a04010022003c821c02020000000000140000000000000000 24",
            ),
            (
                "restore",
                "1a04010012003c921c02020000000000140000000000000000 24",
            ),
        ] {
            let bytes = hex(&bytes.replace(' ', ""));
            assert_eq!(&layer2_frame(step).unwrap()[..], &bytes[..], "{step}");
        }
    }

    /// Live #285: F10's record on key layer 2, `RGBGUI_AK820_STEP` = `deep` or `restore`. Needs
    /// the board on key layer 2 in Custom (`ak820_live_part2_step` `preset_custom` on layer 1,
    /// then `ak820_live_settings_step` `layer2`). Prints the preset after it: does the record
    /// keep Custom on layer 2? Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_layer2_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_layer2_step",
        ) {
            return;
        }
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        let frame = layer2_frame(&step).unwrap_or_else(|| panic!("unknown step {step}"));
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        eprintln!(
            "before: layer {} preset {}",
            state.profile, state.hall_preset
        );
        // the restore must go out even if `deep` moved the preset
        assert!(
            state.profile == 4 && (step == "restore" || state.hall_preset == CUSTOM_PRESET),
            "needs key layer 2, and Custom for deep: not writing"
        );
        eprintln!("SET {:02x?}", &frame[..26]);
        link.write(&frame)
            .expect("SET failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read-back failed: stop");
        eprintln!(
            "after: layer {} preset {}",
            after.profile, after.hall_preset
        );
        let expected = State {
            // a restore from another preset may select Custom: the last step sets the user's own
            hall_preset: if step == "restore" {
                after.hall_preset
            } else {
                state.hall_preset
            },
            ..state
        };
        assert_eq!(after, expected, "another setting moved");
    }

    /// `sim` in picture mode, with picture 1 shown and every key's colour known.
    fn sim_picture() -> Ak820Max<Fake, FakeClock> {
        let mut dev = sim(&[]);
        dev.link().unwrap();
        dev.state.as_mut().unwrap().led.mode = 13;
        dev.host.picture = vec![Some([1, 2, 3]); 128];
        static DIRS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = format!("rgbgui-pictures-{}-{n}", std::process::id());
        dev.backup_dir = Some(std::env::temp_dir().join(dir));
        dev
    }

    /// The replies to "Apply key colours" on a board that shows picture 1 with `stored` on every
    /// key, and `after` once the pages are out. Makes the backup folder, for `backups`.
    fn apply_answers(dev: &mut Ak820Max<Fake, FakeClock>, stored: Rgb, after: &str) {
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        answers(dev, &[PICTURE_1]);
        let replies = &mut dev.link.as_mut().unwrap().0.transport.replies;
        replies.extend(stored_picture(stored));
        let known = &dev.host.picture_stored;
        if !known.as_ref().is_some_and(|k| same_keys(k, &[stored; 128])) {
            replies.extend(stored_picture(stored)); // read again
        }
        replies.extend([hex(PICTURE_1), hex(after)]);
    }

    /// The board's next replies.
    fn answers(dev: &mut Ak820Max<Fake, FakeClock>, replies: &[&str]) {
        let (link, _) = dev.link.as_mut().unwrap();
        link.transport.replies = replies.iter().map(|r| hex(r)).collect();
    }

    // 0x87 in picture mode with picture 1 or 2 selected, and in Wave
    const PICTURE_1: &str = "870d02040000c8c8";
    const PICTURE_2: &str = "870d02041000c8c8";
    const WAVE: &str = "8704020400b4b4b4";

    #[test]
    fn key_colours_go_to_the_picture_shown() {
        let mut dev = sim_picture();
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        apply_answers(&mut dev, [1, 2, 3], PICTURE_1);
        dev.set("keys_apply", &Value::Trigger).unwrap();
        let mut colors = [[1, 2, 3]; 128];
        colors[5] = [255, 0, 0];
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let pages: Vec<_> = frames.iter().filter(|f| f[0] == op::SET_USERPIC).collect();
        assert_eq!(pages, encode_userpic(&colors).iter().collect::<Vec<_>>());
        assert!(!dev.host.unsaved() && dev.unsaved().is_none());
        backups(dev.backup_dir.take().unwrap());
    }

    /// A key painted with the colour the keyboard has, or painted back to it, is no unsaved
    /// change (#1197). After an upload that broke off nobody knows what the keyboard has.
    #[test]
    fn a_key_painted_back_is_no_unsaved_change() {
        let old = [1, 2, 3];
        let paint = |dev: &mut Ak820Max<Fake, FakeClock>, key, color| {
            dev.set("keys", &Value::LedColor(key, color)).unwrap();
            assert_eq!(dev.host.picture[key], Some(color));
            dev.unsaved().is_some()
        };
        let mut dev = sim_picture();
        assert!(
            paint(&mut dev, 5, old),
            "the keyboard's colours aren't known"
        );
        dev.host.edits.clear();
        dev.host.picture_stored = Some(vec![old; 128]);
        // read before a replug, or the read after it failed (#1213)
        for (read, failed) in [(false, false), (true, true)] {
            (dev.picture_read, dev.picture_failed) = (read, failed);
            assert!(paint(&mut dev, 5, old), "read {read}, failed {failed}");
            dev.host.edits.clear();
        }
        (dev.picture_read, dev.picture_failed) = (true, false);
        let link = dev.link.take();
        assert!(paint(&mut dev, 5, old), "unplugged");
        dev.host.edits.clear();
        dev.link = link;
        assert!(!paint(&mut dev, 5, old));
        assert!(paint(&mut dev, 5, [255, 0, 0]));
        assert!(paint(&mut dev, 6, [255, 0, 0]));
        assert!(paint(&mut dev, 5, old), "key 6 still differs");
        assert!(!paint(&mut dev, 6, old));
        // another picture than the one shown: its colours on the keyboard aren't known
        dev.set("keys@2", &Value::LedColor(5, old)).unwrap();
        assert!(dev.unsaved().is_some());
        dev.host.edits.clear();
        // the picture changed during the upload
        assert!(paint(&mut dev, 5, [255, 0, 0]));
        apply_answers(&mut dev, old, PICTURE_2);
        dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(paint(&mut dev, 5, old));
        backups(dev.backup_dir.take().unwrap());
    }

    /// #327: the pages carry no picture number, so an upload lands on the selected picture.
    #[test]
    fn key_colours_never_go_to_a_picture_not_shown() {
        // the page's picture and the board's, before the first write
        for (shown, id, board) in [(0, "keys_apply", PICTURE_2), (1, "keys_apply@2", PICTURE_1)] {
            let mut dev = sim_picture();
            dev.host.picture_number = shown;
            answers(&mut dev, &[board]);
            let e = dev.set(id, &Value::Trigger).unwrap_err();
            assert!(e.to_string().contains(&picture_name(shown)), "{e}");
            assert!(is_refusal(&e));
            assert!(sim_sets(&dev).is_empty());
        }
        // the board shows Wave, and picture mode would come back with picture 2
        let mut dev = sim_picture();
        dev.host.modes[13] = decode_ledparam(&hex(PICTURE_2));
        answers(&mut dev, &[WAVE]);
        dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(sim_sets(&dev).is_empty());
        // changed after picture mode was selected
        let mut dev = sim_picture();
        let mut replies = vec![WAVE];
        replies.extend(["80010d", "0102", "0102"].repeat(12));
        replies.push(PICTURE_2);
        answers(&mut dev, &replies);
        let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert_eq!(sim_sets(&dev), [op::SET_LEDPARAM]);
        assert!(!is_refusal(&e), "the effect has changed: {e}");
        // changed while the stored colours were read: those may be picture 2's
        let mut dev = sim_picture();
        dev.host.picture[7] = None;
        let mut replies = vec![PICTURE_1];
        replies.extend(["80010d", "0102", "0102"].repeat(12));
        replies.push(PICTURE_2);
        answers(&mut dev, &replies);
        let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(sim_sets(&dev).is_empty() && is_refusal(&e));
        assert_eq!(dev.host.picture[7], None);
    }

    /// A second press right after the first has nothing left to do: no refusal, no upload
    /// (#1121). With new colours, or with another effect or picture on the board, it's refused.
    #[test]
    fn key_colours_applied_twice_are_not_refused() {
        let mut dev = sim_picture();
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        apply_answers(&mut dev, [1, 2, 3], PICTURE_1);
        dev.set("keys_apply", &Value::Trigger).unwrap();
        answers(&mut dev, &[PICTURE_1]);
        dev.set("keys_apply", &Value::Trigger).unwrap();
        for shown in [PICTURE_2, WAVE] {
            answers(&mut dev, &[shown]);
            let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
            assert_eq!(e.to_string(), TOO_SOON);
        }
        dev.set("keys", &Value::LedColor(6, [255, 0, 0])).unwrap();
        answers(&mut dev, &[PICTURE_1]);
        let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert_eq!(e.to_string(), TOO_SOON);
        assert!(dev.host.unsaved());
        assert_eq!(sim_sets(&dev), [op::SET_USERPIC; 7], "one upload");
        backups(dev.backup_dir.take().unwrap());
    }

    #[test]
    fn a_picture_change_during_the_upload_is_reported() {
        let mut dev = sim_picture();
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        apply_answers(&mut dev, [1, 2, 3], PICTURE_2);
        let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("during the upload"), "{e}");
        assert_eq!(sim_sets(&dev), [op::SET_USERPIC; 7]);
        assert!(dev.host.unsaved(), "kept to be applied again");
        // asked about before quitting (#447)
        let lost = dev.unsaved().unwrap();
        assert_eq!(lost, "key colours not applied (Picture 1)");
        backups(dev.backup_dir.take().unwrap());
    }

    /// A refresh: the board's 0x87, its stored picture if every key has the colour `stored`, and
    /// the 0x87 after that read.
    fn refresh(
        dev: &mut Ak820Max<Fake, FakeClock>,
        led: &str,
        stored: Rgb,
        after: &str,
    ) -> Vec<Control> {
        let mut replies: Vec<Report> = PASS.iter().map(|r| hex(r)).collect();
        replies[0] = hex(led);
        replies.extend(stored_picture(stored));
        replies.push(hex(after));
        dev.link.as_mut().unwrap().0.transport.replies = replies;
        dev.cached = false; // not the read right after a painted key
        dev.controls().unwrap()
    }

    /// The replies to one picture read.
    fn stored_picture(color: Rgb) -> Vec<Report> {
        let mut bytes = color.repeat(128).into_iter();
        let page = |_| std::array::from_fn(|_| bytes.next().unwrap_or(0));
        let pages: Vec<Report> = (0..6).map(page).collect();
        let sentinel = hex("80010d");
        pages.into_iter().flat_map(|p| [sentinel, p, p]).collect()
    }

    /// The board went to picture 2 between a refresh's 0x87 and the end of its picture read
    /// (about 3 s): picture 2's colours are neither shown nor uploaded as picture 1's.
    #[test]
    fn colours_read_from_another_picture_are_dropped() {
        let mut dev = sim_picture();
        dev.detected = true;
        dev.host.picture = vec![None; 128];
        refresh(&mut dev, PICTURE_1, [9; 3], PICTURE_2);
        assert_eq!(dev.host.picture, vec![None; 128]);
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        refresh(&mut dev, PICTURE_2, [9; 3], PICTURE_2);
        answers(&mut dev, &[PICTURE_2]);
        dev.set("keys_apply", &Value::Trigger).unwrap_err();
        refresh(&mut dev, PICTURE_1, [1; 3], PICTURE_1);
        apply_answers(&mut dev, [1; 3], PICTURE_1);
        dev.set("keys_apply", &Value::Trigger).unwrap();
        let mut colors = [[1; 3]; 128];
        colors[5] = [255, 0, 0];
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let pages: Vec<_> = frames.iter().filter(|f| f[0] == op::SET_USERPIC).collect();
        assert_eq!(pages, encode_userpic(&colors).iter().collect::<Vec<_>>());
        backups(dev.backup_dir.take().unwrap());
    }

    /// #367: the keyboard went away, got another picture 1 from another program and came back
    /// before the next read; the user applies the key colours.
    #[test]
    fn colours_applied_over_a_replug_replace_only_what_the_page_showed() {
        let mut dev = sim_picture();
        dev.detected = true;
        refresh(&mut dev, PICTURE_1, [1; 3], PICTURE_1);
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        // on the dead handle: the first request fails
        let dir = dev.backup_dir.clone();
        FAIL_SET.with(|f| f.set(Some(op::GET_LEDPARAM)));
        dev.set("keys_apply", &Value::Trigger).unwrap_err();
        FAIL_SET.with(|f| f.set(None));
        assert!(dev.link.is_none(), "closed");
        dev.open = std::mem::replace(&mut sim(&[]).open, Box::new(|| unreachable!()));
        dev.link().unwrap();
        dev.backup_dir = dir;
        // again, when no read came in between
        apply_answers(&mut dev, [7; 3], PICTURE_1);
        let e = dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("has changed on the keyboard"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        // the page has shown the other picture: replaced, with a backup
        apply_answers(&mut dev, [7; 3], PICTURE_1);
        dev.set("keys_apply", &Value::Trigger).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_USERPIC; 7]);
        let kept = backups(dev.backup_dir.take().unwrap());
        assert!(kept.iter().any(|(_, b)| b[..] == [7; 3 * 128]), "{kept:?}");
    }

    /// Another program changed picture 1 while picture 2 was shown, or while the link was down:
    /// the keys the user didn't set follow the board.
    #[test]
    fn keys_not_set_follow_the_board() {
        let mut dev = sim_picture();
        dev.detected = true;
        refresh(&mut dev, PICTURE_1, [1; 3], PICTURE_1);
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        refresh(&mut dev, PICTURE_2, [9; 3], PICTURE_2);
        refresh(&mut dev, PICTURE_1, [7; 3], PICTURE_1);
        assert_eq!(dev.host.picture[5..7], [Some([255, 0, 0]), Some([7; 3])]);
        dev.picture_read = false; // as after a reopen
        refresh(&mut dev, PICTURE_1, [8; 3], PICTURE_1);
        assert_eq!(dev.host.picture[5..7], [Some([255, 0, 0]), Some([8; 3])]);
    }

    /// Colours and Apply queued while the page showed picture 1, with the worker's read after
    /// each: once the board has moved to picture 2, none of them may reach it.
    #[test]
    fn queued_key_colours_stay_with_their_picture() {
        let mut dev = sim_picture();
        dev.detected = true;
        let state = |c: &[Control]| match &c.iter().find(|c| c.id == "keys_state").unwrap().kind {
            Kind::Readout(t) => t.clone(),
            k => panic!("{k:?}"),
        };
        let red = [255, 0, 0];
        for slot in [5, 6, 7] {
            dev.set("keys", &Value::LedColor(slot, red)).unwrap();
            let c = refresh(&mut dev, PICTURE_2, [9; 3], PICTURE_2);
            assert!(c.iter().any(|c| c.id == "keys_apply@2"));
            assert_eq!(state(&c), "Nothing to apply. Other unsaved: Picture 1");
        }
        answers(&mut dev, &[PICTURE_2]);
        dev.set("keys_apply", &Value::Trigger).unwrap_err();
        assert!(sim_sets(&dev).is_empty());
        assert_eq!(
            dev.host.picture,
            vec![Some([9; 3]); 128],
            "picture 2 has none of them"
        );
        // back on picture 1, they're there to apply
        let c = refresh(&mut dev, PICTURE_1, [1, 2, 3], PICTURE_1);
        assert_eq!(state(&c), "Unsaved changes");
        assert_eq!(dev.host.picture[5..9], [red, red, red, [1, 2, 3]].map(Some));
        apply_answers(&mut dev, [1, 2, 3], PICTURE_1);
        dev.set("keys_apply", &Value::Trigger).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_USERPIC; 7]);
        backups(dev.backup_dir.take().unwrap());
    }

    #[test]
    fn picture_ids_go_there_and_back() {
        for n in 0..3 {
            let id = picture_control("keys", n);
            assert_eq!(control_picture(&id), Some(("keys", n)), "{id}");
        }
        for bad in [
            "keys@0", "keys@4", "keys@", "keys@x", "keys@999", "effect@2",
        ] {
            assert_eq!(control_picture(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_picture_guard_holds_when_the_cache_is_stale() {
        // the page says Wave with direction 2; the board is in picture mode (fresh 0x87), where
        // the same option would pick a stored picture
        let mut dev = sim(&["870d02040000c8c8"]);
        dev.state = Some(State {
            led: LedParam {
                mode: 4,
                speed: 2,
                brightness: 4,
                flags: 0x10,
                rgb: [0; 3],
            },
            ..captured_state()
        });
        dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
        let e = dev.set("direction@4", &Value::Index(1)).unwrap_err();
        assert!(e.to_string().contains("now shows Per-key"), "{e}");
        assert!(sim_sets(&dev).is_empty());
    }

    #[test]
    fn wire_0_carries_into_an_effect_not_read_yet() {
        let fast = State {
            led: LedParam {
                speed: 0,
                ..captured_state().led
            },
            ..captured_state()
        };
        let r = encode_change(&fast, &[], "effect", &Value::Index(1)).unwrap();
        assert_eq!(r[2], 0, "speed 4 (wire 0) kept");
    }

    #[test]
    fn clock_frames_are_exact_and_checked() {
        // 2026-12-22 04:31:07: year big-endian, Bit7 at byte 7 over the opcode alone
        let r = encode_clock(2026, [12, 22, 4, 31, 7]).unwrap();
        assert_eq!(&r[..15], &hex("28000000000000d707ea0c16041f07")[..15]);
        assert!(r[15..].iter().all(|b| *b == 0));
        assert_eq!(encode_clock(2026, [12, 31, 23, 59, 60]).unwrap()[14], 59); // leap second
        for bad in [
            [0, 1, 0, 0, 0],
            [13, 1, 0, 0, 0],
            [1, 0, 0, 0, 0],
            [1, 32, 0, 0, 0],
            [1, 1, 24, 0, 0],
            [1, 1, 0, 60, 0],
        ] {
            assert!(encode_clock(2026, bad).is_none(), "{bad:?}");
        }
        assert!(encode_clock(1999, [1, 1, 0, 0, 0]).is_none());
        assert!(
            encode_clock(2026, [1, 1, 0, 0, 255]).is_none(),
            "the out-of-range sentinel"
        );
        let (year, [month, day, hour, minute, second]) = local_time().unwrap();
        eprintln!("local_time {year}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
        assert!(year >= 2026 && (1..=12).contains(&month) && (1..=31).contains(&day));
    }

    /// #586: the zone is read again each time. In a process of its own, as it changes TZ.
    #[test]
    fn the_local_time_follows_the_time_zone() {
        if std::env::var_os("RGBGUI_TEST_ZONE").is_none() {
            let me = "devices::ajazz_ak820_max::tests::the_local_time_follows_the_time_zone";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", me, "--nocapture"])
                .env("RGBGUI_TEST_ZONE", "1")
                .env("TZ", "UTC0")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let hour = || local_time_at(0).unwrap().1[2];
        assert_eq!(hour(), 0);
        // SAFETY: the only test in this process
        unsafe { std::env::set_var("TZ", "EAST-5") };
        assert_eq!(hour(), 5);
    }

    #[test]
    fn set_syncs_the_screen_clock_with_one_write() {
        let mut dev = sim(&[]);
        dev.set("screen_clock", &Value::Trigger).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_CLOCK]);
    }

    #[test]
    fn still_pictures_encode_column_by_column_in_big_endian_565() {
        // asymmetric: green at (0,0), blue at (0,1), red at (1,0); a mirror-image bug moves them
        let mut px = vec![[0u8; 3]; SCREEN_SIDE * SCREEN_SIDE];
        px[0] = [0, 255, 0];
        px[SCREEN_SIDE] = [0, 0, 255]; // x 0, y 1
        px[1] = [255, 0, 0]; // x 1, y 0
        let (start, pages) = encode_still(2, &px).unwrap();
        assert_eq!(
            &start[..18],
            &hex("a5020100008000d7000080800000000000 00"
                .replace(' ', "")
                .as_str())[..18]
        );
        assert!(start[18..].iter().all(|b| *b == 0));
        assert_eq!(pages.len(), 586);
        assert_eq!(&pages[0][..12], &hex("250201000000389f07e0001f")[..12]);
        // red: stream byte 256 (column 1, row 0) = page 4, offset 32
        assert_eq!(&pages[4][..8], &hex("250201000400389b")[..8]);
        assert_eq!(&pages[4][40..42], &[0xF8, 0x00]);
        assert_eq!(&pages[585][..8], &hex("2502010049020884")[..8]);
        assert!(pages[585][16..].iter().all(|b| *b == 0));
        assert!(screen_upload_ok(&start, &pages));
        assert!(encode_still(5, &px).is_none() && encode_still(0, &px[1..]).is_none());
    }

    #[test]
    fn screen_uploads_are_refused_unless_whole_and_in_order() {
        let px = vec![[9u8; 3]; SCREEN_SIDE * SCREEN_SIDE];
        let (start, pages) = encode_still(0, &px).unwrap();
        let resealed = |mut r: Report, i: usize, v: u8| {
            r[i] = v;
            r[7] = ck(&r[..7]);
            r
        };
        // the announce: length, box, frame count and slot are fixed for a still
        for bad in [
            resealed(start, 4, 2),
            resealed(start, 1, 5),
            resealed(start, 2, 2),
            resealed(start, 3, 50),
        ] {
            assert!(!payload_ok(&bad) && !screen_upload_ok(&bad, &pages));
        }
        let mut wide = start;
        wide[10] = 129;
        assert!(!payload_ok(&wide));
        // a page: too long, empty, past the end, bytes past its length
        let mut tail = pages[585];
        tail[16] = 1;
        for bad in [
            resealed(pages[0], 6, 57),
            resealed(pages[0], 6, 0),
            resealed(pages[0], 5, 3),
            tail,
        ] {
            assert!(!payload_ok(&bad));
        }
        // the whole: a page missing, two swapped, another slot, a short page mid-stream
        let mut v = pages.clone();
        v.pop();
        assert!(!screen_upload_ok(&start, &v));
        let mut v = pages.clone();
        v.swap(1, 2);
        assert!(!screen_upload_ok(&start, &v));
        let mut v = pages.clone();
        v[3] = resealed(v[3], 1, 1);
        assert!(!screen_upload_ok(&start, &v));
        // a page whose length alone is wrong: black, so the bytes past it are zero anyway
        let (start, pages) = encode_still(0, &vec![[0u8; 3]; SCREEN_SIDE * SCREEN_SIDE]).unwrap();
        assert!(screen_upload_ok(&start, &pages));
        let mut v = pages.clone();
        v[3] = resealed(v[3], 6, 8);
        assert!(payload_ok(&v[3]) && !screen_upload_ok(&start, &v));
        // the last page claiming a full 56 bytes, 48 past the announced length
        let mut v = pages.clone();
        v[585] = resealed(v[585], 6, 56);
        assert!(payload_ok(&v[585]) && !screen_upload_ok(&start, &v));
    }

    fn still(slot: u8) -> (Report, Vec<Report>) {
        encode_still(slot, &vec![[9u8; 3]; SCREEN_SIDE * SCREEN_SIDE]).unwrap()
    }

    #[test]
    fn screen_uploads_wait_for_ready_then_pace_the_pages() {
        // not ready, a stale reply, then ready
        let mut l = link(&["a500", "8701", "a501"]);
        let (start, pages) = still(0);
        l.upload_screen(&start, &pages).unwrap();
        let log = &l.transport.log;
        let ops: Vec<_> = log.iter().map(|e| (e.1, e.2)).collect();
        let announce = [('S', 0xA5), ('G', 0)];
        assert_eq!(ops[..6], [announce, announce, announce].concat());
        assert!(ops[6..].iter().all(|o| *o == ('S', 0x25)) && ops.len() == 6 + 586);
        for w in log[..6].windows(2) {
            assert!(
                w[1].0 - w[0].0 >= SCREEN_READY_DELAY,
                "ready poll pacing: {w:?}"
            );
        }
        assert!(
            log[6].0 - log[5].0 >= SCREEN_READY_DELAY,
            "pause after ready"
        );
        assert!(
            log[7..]
                .iter()
                .zip(&log[6..])
                .all(|(b, a)| b.0 - a.0 >= SCREEN_GAP)
        );
        let end = log.last().unwrap().0;
        assert_eq!(l.pacing.quiet_until, end + POST_SET);
        // the next upload waits out the cooldown from this one's end
        l.transport.replies.push(hex("a501"));
        l.upload_screen(&start, &pages).unwrap();
        let again = l.transport.log[6 + 586].0;
        assert!(again - end >= UPLOAD_INTERVAL);
    }

    #[test]
    fn a_screen_that_never_answers_ready_gets_no_pages() {
        let mut l = link(&["a500"; 10]);
        let (start, pages) = still(1);
        assert!(l.upload_screen(&start, &pages).is_err());
        assert_eq!(sent(&l), [0xA5; 10]);
        assert!(
            l.pacing.last_upload.is_some(),
            "a failed upload still starts the cooldown"
        );
        assert_eq!(
            l.pacing.quiet_until,
            l.transport.log.last().unwrap().0 + POST_SET
        );
    }

    /// #597: as an animation, a still picture stops when the computer was suspended meanwhile.
    #[test]
    fn a_still_picture_stops_after_a_suspend() {
        /// Sleeps for a minute after the 20th picture page.
        struct Suspending(Fake);
        impl Transport for Suspending {
            fn set(&mut self, report: &Report) -> io::Result<()> {
                self.0.set(report)?;
                let pages = self.0.log.iter().filter(|e| e.2 == op::SCREEN_DATA);
                if pages.count() == 20 {
                    ASLEEP.with(|a| a.set(Duration::from_secs(60)));
                }
                Ok(())
            }
            fn get(&mut self) -> io::Result<Report> {
                self.0.get()
            }
        }
        let l = link(&["a501"]);
        let clock = l.clock.clone();
        let mut l = Link::new(Suspending(l.transport), clock);
        let (start, pages) = still(0);
        let e = l.upload_screen(&start, &pages);
        ASLEEP.with(|a| a.set(Duration::ZERO));
        let e = e.unwrap_err().to_string();
        assert!(e.contains("suspended") && e.contains("incomplete"), "{e}");
        assert_eq!(l.transport.0.log.last().unwrap().2, op::SCREEN_DATA);
        assert_eq!(l.transport.0.frames.len(), 1 + 20);
    }

    #[test]
    fn screen_opcodes_have_no_path_but_the_checked_upload() {
        let (start, pages) = still(0);
        let mut l = link(&[]);
        let denied = |r: io::Result<()>| r.unwrap_err().kind() == io::ErrorKind::PermissionDenied;
        // real, valid frames: refused by every other path
        assert!(denied(l.write(&start)) && denied(l.write(&pages[0])));
        assert!(l.query(&start).unwrap_err().kind() == io::ErrorKind::PermissionDenied);
        assert!(denied(l.write_pages(&pages)) && denied(l.write_pages(&[start])));
        // and the upload path takes only a whole, ordered upload
        assert!(denied(l.upload_screen(&start, &pages[1..])));
        assert!(denied(l.upload_screen(&pages[0], &pages)));
        assert!(l.transport.log.is_empty());
    }

    #[test]
    fn set_uploads_a_screen_picture_once_per_cooldown() {
        let pixels = vec![[9u8; 3]; SCREEN_SIDE * SCREEN_SIDE];
        let mut dev = sim(&["a501"]);
        dev.set("screen_picture", &Value::Picture(4, pixels.clone()))
            .unwrap();
        let ops = sent(&dev.link.as_ref().unwrap().0);
        let upload: Vec<u8> = ops
            .into_iter()
            .filter(|o| *o != op::IDENTIFY && *o != op::GET_REV)
            .collect();
        assert_eq!(upload[0], op::SCREEN_START);
        assert!(upload[1..].iter().all(|o| *o == op::SCREEN_DATA) && upload.len() == 587);
        // every frame goes to the slot picked: Picture 5 is slot 4
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let screen = frames
            .iter()
            .filter(|f| [op::SCREEN_START, op::SCREEN_DATA].contains(&f[0]));
        assert_eq!(screen.clone().count(), 587);
        assert!(screen.into_iter().all(|f| f[1] == 4));
        // within the cooldown: refused before anything is sent
        let again = dev.set("screen_picture", &Value::Picture(0, pixels.clone()));
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        let c = controls_for(
            "1.13",
            &captured_state(),
            &Host {
                upload_ready: false,
                ..Host::default()
            },
        );
        assert!(!c.iter().find(|c| c.id == "screen_picture").unwrap().enabled);
        // a sixth slot or a wrong size never reaches the link
        let mut dev = sim(&[]);
        for bad in [
            Value::Picture(5, pixels),
            Value::Picture(0, vec![[0; 3]; 10]),
        ] {
            let err = dev.set("screen_picture", &bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(dev.link.is_none());
    }

    /// Unplugged before the first byte, the stored picture is whole: a refusal. After a page it
    /// isn't known.
    #[test]
    fn a_picture_upload_to_an_unplugged_keyboard_is_refused_before_it_starts() {
        let picture = Value::Picture(0, vec![[9u8; 3]; SCREEN_SIDE * SCREEN_SIDE]);
        let mut dev = sim(&["a501"]);
        dev.link().unwrap();
        let sets = sent(&dev.link.as_ref().unwrap().0).len();
        GONE.set(Some(libc::ENODEV));
        let e = dev.set("screen_picture", &picture).unwrap_err();
        GONE.set(None);
        assert!(is_refusal(&e), "{e}");
        assert_eq!(sent(&dev.link.as_ref().unwrap().0).len(), sets);
        // nothing was sent, so no wait before the next try; this one is cut short
        FAIL_SET.set(Some(op::SCREEN_DATA));
        let e = dev.set("screen_picture", &picture).unwrap_err();
        FAIL_SET.set(None);
        assert!(!is_refusal(&e), "{e}");
        assert!(dev.link.is_none());
    }

    /// Still away, with its state read before or not (as after a factory reset): nothing goes out
    /// (#1177).
    #[test]
    fn a_picture_upload_without_a_link_is_refused() {
        let picture = Value::Picture(0, vec![[9u8; 3]; SCREEN_SIDE * SCREEN_SIDE]);
        let mut dev = sim(&[]);
        dev.open = Box::new(|| Err(io::ErrorKind::NotFound.into()));
        for read in [true, false] {
            if !read {
                dev.state = None;
            }
            let e = dev.set("screen_picture", &picture).unwrap_err();
            assert!(is_refusal(&e), "{read}: {e}");
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "{read}: {e}");
        }
    }

    /// Mod-tap keys use the taps map only, DKS keys all three.
    #[test]
    fn the_extra_maps_name_the_key_modes_that_use_them() {
        let controls = keymap_controls(&Stored::new(), &mut Actions::default());
        for (layer, mod_tap) in [
            (Layer::Tap1, true),
            (Layer::Dks3, false),
            (Layer::Dks4, false),
        ] {
            let help = &controls.iter().find(|c| c.id == layer.id()).unwrap().help;
            let refused = layer.refusal().to_string();
            for text in [help.clone().unwrap(), refused] {
                assert!(text.contains("DKS key"), "{text}");
                assert_eq!(text.to_lowercase().contains("mod-tap"), mod_tap, "{text}");
            }
        }
    }

    #[test]
    fn toggle_modes_encode_the_reviewed_records() {
        let toggle = |mode| {
            encode_hall_key(
                0,
                60,
                &HallKey {
                    mode,
                    ..HALL_DEFAULT
                },
            )
            .unwrap()
        };
        let tail = "1c0202000000000014000000000000000024";
        assert_eq!(
            &toggle(0x04)[..26],
            &hex(&format!("1a000104120 03c92{tail}").replace(' ', ""))[..26]
        );
        assert_eq!(
            &toggle(0x05)[..26],
            &hex(&format!("1a00010512003c91{tail}"))[..26]
        );
        // the per-key control: the toggles (2, 3) and mod-tap (4), nothing else new
        let k = |v| hall_change(HALL_DEFAULT, "hall_mode", v).map(|k| k.mode);
        assert_eq!((k(2.0), k(3.0)), (Some(0x04), Some(0x05)));
        assert_eq!((k(4.0), k(5.0), k(6.0)), (Some(MOD_TAP), Some(DKS), None));
        assert!(k(6.0).is_none() && k(2.5).is_none());
        // no gamepad or snap, never rapid trigger with an advanced mode, and DKS needs a start point
        let mut r = toggle(0x04);
        for mode in [0x01, 0x02, 0x06, 0x07, 0x83, 0x84, 0x85] {
            r[3] = mode;
            assert!(!payload_ok(&r), "{mode:#04x}");
        }
    }

    /// A raw keymap page read: the 0x80 sentinel, then the page twice.
    fn page_reads(page: &str) -> [&str; 3] {
        ["80010d", page, page]
    }

    /// The keymap pages a simulated keyboard was asked for: (layer, page) of every 0x89 sent.
    fn page_requests(dev: &Ak820Max<Fake, FakeClock>) -> Vec<(u8, u8)> {
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        frames
            .iter()
            .filter(|f| f[0] == op::GET_KEYMATRIX)
            .map(|f| (f[1], f[2]))
            .collect()
    }

    /// `key_slots` at F10 (slot 60, page 3): each of layers 0..3 read twice.
    const F10_LAYERS_0_TO_3: [(u8, u8); 8] = [
        (0, 3),
        (0, 3),
        (1, 3),
        (1, 3),
        (2, 3),
        (2, 3),
        (3, 3),
        (3, 3),
    ];

    #[test]
    fn toggle_reads_the_auxiliary_slots_first() {
        // Custom on layer 0, layers 1..3 empty at F10: the toggle record goes out
        let mut replies = vec!["8500", "9d03"];
        for _ in 0..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = sim_with_layers(&replies);
        dev.set("hall_mode", &Value::KeyValue(60, 2.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY]);
        assert_eq!(
            page_requests(&dev),
            F10_LAYERS_0_TO_3,
            "layers 0..3 at F10's page"
        );
        assert_eq!(
            dev.link
                .as_ref()
                .unwrap()
                .0
                .transport
                .frames
                .last()
                .unwrap()[3],
            0x04
        );
        assert_eq!(dev.host.hall[60].map(|k| k.mode), Some(0x04));
        // its mark can't be saved (no section can have this name): refused, nothing sent (#835)
        let mut dev = sim_with_layers(&replies);
        dev.modes_key = "bad]mark".into();
        let e = dev.set("hall_mode", &Value::KeyValue(60, 2.0)).unwrap_err();
        assert!(
            is_refusal(&e) && e.to_string().contains("that failed"),
            "{e}"
        );
        assert!(sim_sets(&dev).is_empty());
        // layer 2 holds a DKS action at F10 (slot 60 = page 3, offset 48): a toggle empties it
        // first (backed up), then sends its record
        let bound = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(""));
        replies.extend(page_reads(""));
        replies.extend(page_reads(&bound));
        replies.extend(page_reads(""));
        replies.extend(page_reads(&bound)); // the clear's pre-read
        replies.extend(page_reads("")); // and its read-back
        let mut dev = sim_with_layers(&replies);
        let mut row3 = [[0u8; 4]; 128];
        row3[60] = [0, 0, 0x43, 0];
        dev.stored.layers[Layer::Dks3.index()] = Some(row3);
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        dev.set("hall_mode", &Value::KeyValue(60, 3.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT, op::SET_HALL_KEY]);
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let clear = frames.iter().find(|f| f[0] == op::SET_KEY_SLOT).unwrap();
        assert_eq!(&clear[..12], &hex("13023c00000000ae00000000")[..12]);
        let _ = std::fs::remove_dir_all(dev.backup_dir.clone().unwrap());
    }

    #[test]
    fn auxiliary_bindings_take_only_their_own_path() {
        let tap = encode_binding(1, 60, [0, 0, 0x2C, 0]).unwrap();
        assert_eq!(&tap[..12], &hex("13013c00000000af00002c00")[..12]);
        assert!(tap[12..].iter().all(|b| *b == 0));
        // layers 1..3 only (0 and 4 are base layers, 5..7 wait for layer 2), real keys, never Esc,
        // Fn or the knob
        for (layer, slot) in [
            (0, 60),
            (4, 60),
            (5, 60),
            (6, 60),
            (7, 60),
            (1, 0),
            (1, 65),
            (1, 53),
            (1, 127),
        ] {
            assert!(
                encode_binding(layer, slot, [0, 0, 0x2C, 0]).is_none(),
                "{layer} {slot}"
            );
        }
        let mut l = link(&[]);
        let denied = |r: io::Result<()>| r.unwrap_err().kind() == io::ErrorKind::PermissionDenied;
        assert!(denied(l.write(&tap)), "write refuses auxiliary layers");
        let base = encode_key_slot(0, 60, [0, 0, 0x2C, 0]).unwrap();
        assert!(
            denied(l.write_binding(&base)),
            "write_binding refuses the base layers"
        );
        assert!(l.transport.log.is_empty());
        assert!(l.write_binding(&tap).is_ok());
        // the mod-tap record: byte 3 = 03, hold time 200 ms in byte 16
        let record = encode_hall_key(
            0,
            60,
            &HallKey {
                mode: MOD_TAP,
                ..HALL_DEFAULT
            },
        )
        .unwrap();
        assert_eq!(
            &record[..26],
            &hex("1a00010312003c931c0202000000000014000000000000000024")[..26]
        );
    }

    /// A simulated keyboard with layer 1 loaded (F10 = slot 60 types F10), an empty tap layer
    /// and a scratch backup folder, the link open.
    fn sim_with_layers(replies: &[&str]) -> Ak820Max<Fake, FakeClock> {
        let mut dev = sim(replies);
        dev.link().unwrap();
        let mut base = [[0u8; 4]; 128];
        base[60] = [0, 0, 0x43, 0];
        dev.stored.layers[Layer::Base1.index()] = Some(base);
        dev.stored.layers[Layer::Tap1.index()] = Some([[0; 4]; 128]);
        let dir = std::env::temp_dir().join(format!(
            "rgbgui-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        dev.backup_dir = Some(dir);
        dev
    }

    /// Not `PermissionDenied`: the page would say "No permission" and name an opcode.
    #[test]
    fn an_action_a_key_cannot_take_is_refused_in_plain_words() {
        let mut dev = sim_with_layers(&[]);
        dev.stored.layers[Layer::Fn.index()] = Some([[0; 4]; 128]);
        for (layer, slot, code, why) in [
            (Layer::Base1, 0, [0, 0, 4, 0], "Esc and Fn keep"),
            (Layer::Fn, 65, [0, 0, 4, 0], "on the Fn layer"),
            (Layer::Tap1, 0, [0, 0, 4, 0], "no extra actions"),
        ] {
            let e = dev.write_slot(layer, slot, code, None).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported);
            assert!(e.to_string().contains(why), "{e}");
        }
        assert!(sim_sets(&dev).is_empty() && page_requests(&dev).is_empty());
        assert!(!dev.backup_dir.as_ref().unwrap().exists());
    }

    /// #355: what another program put in a layer after our first change is backed up as well;
    /// our own changes aren't.
    #[test]
    fn a_layer_changed_by_another_program_is_backed_up_again() {
        let page = |codes: &[&str]| format!("{}{}", "0".repeat(96), codes.concat()); // slot 60 on
        let (f10, f11, f12, new) = ("00004300", "00004400", "00004500", "00004600");
        let ours = page(&[f10, f12]);
        let theirs = page(&[f10, f12, f11]);
        let done = page(&[f10, f12, new]);
        let (start, first) = (page(&[f10]), page(&[f10, f11]));
        let mut replies = Vec::new();
        for p in [&start, &first, &first, &ours, &theirs] {
            replies.extend(page_reads(p)); // two changes, then a refused pre-read
        }
        replies.push("80010d"); // the layer, read whole again
        for n in 0..8 {
            let p = if n == 3 { theirs.as_str() } else { "" };
            replies.extend([p, p]);
        }
        replies.extend(page_reads(&theirs));
        replies.extend(page_reads(&done));
        let mut dev = sim_with_layers(&replies);
        let dir = dev.backup_dir.clone().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let write = |dev: &mut Ak820Max<Fake, FakeClock>, slot, code| {
            dev.write_slot(Layer::Base1, slot, [0, 0, code, 0], None)
        };
        write(&mut dev, 61, 0x44).unwrap();
        let saved = std::fs::read(dir.join("keymap_1.bin")).unwrap();
        write(&mut dev, 61, 0x45).unwrap();
        let again = dir.join("keymap_1-2.bin");
        assert!(!again.exists(), "our own change needs no backup");
        let e = write(&mut dev, 62, 0x46).unwrap_err();
        assert!(e.to_string().contains("changed on the keyboard"), "{e}");
        // #445: the press's other keys, and a quick second press, are refused with no transfer
        let transfers = page_requests(&dev).len();
        for slot in [62, 63] {
            let e = write(&mut dev, slot, 0x46).unwrap_err();
            assert!(e.to_string().contains("still loading"), "{e}");
        }
        assert_eq!(page_requests(&dev).len(), transfers);
        // idle time loads the layer for the page; the next press goes through
        dev.background(Duration::from_millis(500), &|| false)
            .unwrap();
        write(&mut dev, 62, 0x46).unwrap();
        assert_eq!(
            std::fs::read(&again).unwrap()[61 * 4..63 * 4],
            hex("0000450000004400")[..8]
        );
        assert_eq!(std::fs::read(dir.join("keymap_1.bin")).unwrap(), saved);
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT; 3]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mod_tap_writes_the_tap_binding_then_the_record() {
        let tapped = format!("{}00004300", "0".repeat(96)); // page 3 with F10 at offset 48
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&tapped)); // layer 0: F10 types F10
        for _ in 1..=3 {
            replies.extend(page_reads("")); // the auxiliary slots, empty
        }
        replies.extend(page_reads("")); // write_key_slot's pre-read of layer 1
        replies.extend(page_reads(&tapped)); // and its read-back
        let mut dev = sim_with_layers(&replies);
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT, op::SET_HALL_KEY]);
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let tap = frames.iter().find(|f| f[0] == op::SET_KEY_SLOT).unwrap();
        assert_eq!(
            &tap[..12],
            &hex("13013c00000000af00004300")[..12],
            "tap = the key's layer-1 action"
        );
        assert_eq!(frames.last().unwrap()[3], MOD_TAP);
        assert_eq!(dev.host.hall[60].map(|k| k.mode), Some(MOD_TAP));
        let mut want = F10_LAYERS_0_TO_3.to_vec();
        want.extend([(1, 3); 4]); // the tap write's pre-read and read-back
        assert_eq!(page_requests(&dev), want);
        let dir = dev.backup_dir.clone().unwrap();
        assert!(
            dir.join("keymap_1_tap.bin").exists(),
            "the tap layer is backed up first"
        );
        let _ = std::fs::remove_dir_all(dir);
        // a tap action is refused for a key not in mod-tap mode
        let mut dev = sim_with_layers(&[]);
        let i = keymap_keys().iter().position(|(_, s)| *s == 61).unwrap();
        let r = dev.set(
            "keymap_1_tap",
            &Value::Action(i, Action::Keys(vec![0x0007_002C])),
        );
        let e = r.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{e}");
        assert_eq!(
            e.to_string(),
            "The \"0\" key needs the Mod-tap or DKS key mode for this action (set with this app)"
        );
        // Esc, Fn and the knob take none in any mode, so they aren't told to set one (#755)
        let i = |slot: u8| keymap_keys().iter().position(|(_, s)| *s == slot).unwrap();
        for slot in [0, 65, 53, 90, 91] {
            for layer in Layer::AUX {
                let sleep = Value::Action(i(slot), Action::Keys(vec![0x0007_002C]));
                let e = dev.set(layer.id(), &sleep).unwrap_err().to_string();
                assert!(e.contains("take no extra actions"), "{slot}: {e}");
            }
        }
        assert!(sim_sets(&dev).is_empty());
    }

    /// A simulated keyboard sharing `key`'s marks, as after a restart.
    fn restarted(key: &str, replies: &[&str]) -> Ak820Max<Fake, FakeClock> {
        let mut dev = sim_with_layers(replies);
        dev.modes_key = key.into();
        dev.marks = load_marks(key);
        dev.values = load_values(key, 0);
        dev.host.hall2_last = load_values(key, 4);
        dev
    }

    /// F10 remapped to Fn: refused by the mode guard itself, before anything is read or sent.
    fn fn_remap_refused(dev: &mut Ak820Max<Fake, FakeClock>) -> bool {
        let k = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        let fn_named = dev.actions.decode([0x0A, 0x01, 0, 0], Layer::Base1, 60);
        let r = dev.set("keymap_1", &Value::Action(k, fn_named));
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        r.is_err_and(|e| {
            let e = e.to_string();
            e.contains("set its Key mode to Normal") || e.contains("can't be read")
        }) && frames
            .iter()
            .all(|f| f[0] != op::SET_KEY_SLOT && f[0] != op::GET_KEYMATRIX)
    }

    #[test]
    fn a_mode_set_in_an_earlier_run_still_blocks_an_fn_remap() {
        let key = format!("restart-{}", std::process::id());
        // run 1 toggles F10; run 2 knows only the mark
        let mut replies = vec!["8500", "9d03"];
        for _ in 0..=3 {
            replies.extend(page_reads(""));
        }
        let mut run1 = restarted(&key, &replies);
        run1.set("hall_mode", &Value::KeyValue(60, 2.0)).unwrap();
        let toggle = Mark {
            mode: 0x04,
            landed: true,
        };
        assert_eq!(load_marks(&key).unwrap()[60], toggle);
        let mut run2 = restarted(&key, &[]);
        assert_eq!(run2.host.hall[60], None, "nothing known this session");
        assert!(fn_remap_refused(&mut run2));
        // a Normal record that landed clears the mark (layers 1..3 empty: just the record)
        let mut run3 = restarted(&key, &replies);
        run3.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap();
        assert_eq!(sim_sets(&run3), [op::SET_HALL_KEY]);
        assert_eq!(load_marks(&key), Some([Mark::default(); 128]));
        // a change other than Key mode on a key known only by its mark: refused, as its hold
        // time (or grid) would go out as defaults; nothing read or sent, the mark stays
        let tapped = Mark {
            mode: MOD_TAP,
            landed: true,
        };
        restarted(&key, &[]).mark(60, tapped).unwrap();
        let mut run4 = restarted(&key, &[]);
        let e = run4
            .set("hall_actuation", &Value::KeyValue(60, 1.5))
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "The \"F10\" key was set to Mod-tap before, and its hold time isn't known any more: \
             pick its Key mode again first (the hold time then starts from 200 ms)"
        );
        assert!(
            run4.link.as_ref().unwrap().0.transport.frames.len() <= 2,
            "only identify"
        );
        assert_eq!(load_marks(&key).unwrap()[60], tapped);
        // a landed mod-tap mark lets a tap through after a restart
        let written = format!("{}00002c00", "0".repeat(96));
        let mut replies = Vec::new();
        replies.extend(page_reads("")); // pre-read
        replies.extend(page_reads(&written)); // read-back
        let mut run5 = restarted(&key, &replies);
        std::fs::create_dir_all(run5.backup_dir.as_ref().unwrap()).unwrap();
        let i = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        let space = Value::Action(i, Action::Keys(vec![0x0007_002C]));
        run5.set("keymap_1_tap", &space).unwrap();
        assert_eq!(sim_sets(&run5), [op::SET_KEY_SLOT]);
        let _ = std::fs::remove_dir_all(run5.backup_dir.clone().unwrap());
        // re-picking Mod-tap on that key, failing at the tap's backup: the mark stays landed
        let f10 = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10));
        for _ in 1..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = restarted(&key, &replies);
        let blocker = std::env::temp_dir().join(format!("rgbgui-test-land-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        dev.backup_dir = Some(blocker.join("inside-a-file"));
        assert!(dev.set("hall_mode", &Value::KeyValue(60, 4.0)).is_err());
        assert!(sim_sets(&dev).is_empty());
        assert_eq!(
            load_marks(&key).unwrap()[60],
            tapped,
            "downgraded to tentative"
        );
        let _ = std::fs::remove_file(blocker);
        // leaving that landed Mod-tap for Normal, failing at the tap slot's backup: the mark goes
        // tentative before any SET, so a later run trusts it for nothing but the Fn guard
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10)); // layer 0
        replies.extend(page_reads(&f10)); // layer 1: the tap
        replies.extend(page_reads(""));
        replies.extend(page_reads(""));
        let mut dev = restarted(&key, &replies);
        let mut taps = [[0u8; 4]; 128];
        taps[60] = [0, 0, 0x43, 0];
        dev.stored.layers[Layer::Tap1.index()] = Some(taps);
        let blocker =
            std::env::temp_dir().join(format!("rgbgui-test-leave-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        dev.backup_dir = Some(blocker.join("inside-a-file"));
        assert!(dev.set("hall_mode", &Value::KeyValue(60, 0.0)).is_err());
        assert!(sim_sets(&dev).is_empty());
        let leaving = Mark {
            mode: MOD_TAP,
            landed: false,
        };
        assert_eq!(load_marks(&key).unwrap()[60], leaving);
        let e = restarted(&key, &[])
            .set("keymap_1_tap", &space)
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("The \"F10\" key needs the Mod-tap or DKS key mode"),
            "{e}"
        );
        let e = restarted(&key, &[])
            .set("hall_actuation", &Value::KeyValue(60, 1.5))
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "The \"F10\" key may be in Mod-tap, and its hold time isn't known any more: pick its \
             Key mode again first (the hold time then starts from 200 ms)"
        );
        // names: quoted, and left or right where two keys share a label
        assert_eq!(key_name(58), "The \",\" key");
        assert_eq!(
            (key_name(4), key_name(76)),
            (
                "The left \"Shift\" key".into(),
                "The right \"Shift\" key".into()
            )
        );
        assert_eq!(
            (key_name(5), key_name(71)),
            (
                "The left \"Ctrl\" key".into(),
                "The right \"Ctrl\" key".into()
            )
        );
        assert_eq!(
            (key_name(23), key_name(59)),
            (
                "The left \"Alt\" key".into(),
                "The right \"Alt\" key".into()
            )
        );
        assert_eq!(key_name(127), "This key");
        assert!(fn_remap_refused(&mut restarted(&key, &[])));
        let _ = std::fs::remove_file(blocker);
        restarted(&key, &[]).mark(60, Mark::default()).unwrap();
        // the mark goes out before the first SET: a change that fails before its record still
        // counts (here the tap write's backup can't be written)
        let f10 = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10));
        for _ in 1..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = restarted(&key, &replies);
        let blocker = std::env::temp_dir().join(format!("rgbgui-test-mark-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        dev.backup_dir = Some(blocker.join("inside-a-file"));
        assert!(dev.set("hall_mode", &Value::KeyValue(60, 4.0)).is_err());
        assert!(sim_sets(&dev).is_empty());
        let tentative = Mark {
            mode: MOD_TAP,
            landed: false,
        };
        assert_eq!(load_marks(&key).unwrap()[60], tentative);
        assert!(fn_remap_refused(&mut restarted(&key, &[])));
        // but it proves nothing: a tap there is refused, as the board may still be Normal
        let e = restarted(&key, &[])
            .set("keymap_1_tap", &space)
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("The \"F10\" key needs the Mod-tap or DKS key mode"),
            "{e}"
        );
        let _ = std::fs::remove_file(blocker);
    }

    /// #429: one change sends all of a key's switch values, so the others are the ones it had
    /// before a restart, not the defaults.
    #[test]
    fn a_keys_other_switch_values_survive_a_restart() {
        let key = format!("values-{}", std::process::id());
        let reads = ["8500", "9d03"];
        let last = |dev: &Ak820Max<Fake, FakeClock>| {
            let r = *dev
                .link
                .as_ref()
                .unwrap()
                .0
                .transport
                .frames
                .last()
                .unwrap();
            assert_eq!(r[0], op::SET_HALL_KEY);
            [r[3], r[4], r[8], r[9], r[10]]
        };
        let mut run1 = restarted(&key, &reads.repeat(2));
        run1.set("hall_actuation", &Value::KeyValue(60, 0.8))
            .unwrap();
        run1.set("hall_release", &Value::KeyValue(60, 0.6)).unwrap();
        let mut run2 = restarted(&key, &reads);
        // the page shows them before the change
        let state = run2.state.clone().unwrap();
        let shown = run2.assemble("1.13", &state);
        let Kind::PerKeyValue { values, .. } = &shown
            .iter()
            .find(|c| c.id == "hall_actuation")
            .unwrap()
            .kind
        else {
            panic!()
        };
        assert!((values[60] - 0.8).abs() < 1e-6 && values[61].is_nan());
        run2.set("hall_rt_press", &Value::KeyValue(60, 0.4))
            .unwrap();
        assert_eq!(last(&run2), [0, 7, 5, 4, 2]);
        // a key never set here starts from the defaults
        let mut run3 = restarted(&key, &reads);
        run3.set("hall_rt_press", &Value::KeyValue(61, 0.4))
            .unwrap();
        assert_eq!(last(&run3), [0, 18, 28, 4, 2]);
        // 1.2.0 reads the marks only, and finds nothing else among them
        assert_eq!(load_marks(&key), Some([Mark::default(); 128]));

        // a line that can't be used is an unknown key, and stays in the file
        let id = values_id(&key, 0);
        let mut saved = crate::config::try_load_in(KEY_MODES, &id).unwrap();
        let good = saved["60"].clone();
        for bad in [
            "",
            "00",
            "zz",
            "ü0ü0ü0ü0",
            &good.replace("07", "ff"),
            &(good + "00"),
        ] {
            saved.insert("60".into(), bad.into());
            saved.insert("999".into(), "?".into());
            crate::config::save_in(KEY_MODES, &id, &saved).unwrap();
            assert_eq!(load_values(&key, 0)[60], None, "{bad}");
        }
        let mut run4 = restarted(&key, &reads);
        run4.set("hall_actuation", &Value::KeyValue(62, 0.8))
            .unwrap();
        let kept = crate::config::try_load_in(KEY_MODES, &id).unwrap();
        assert_eq!((&kept["999"], &kept["60"]), (&"?".into(), &saved["60"]));
    }

    /// #285: key layer 2's are kept too, in a section of their own, and neither layer's values
    /// reach the other's page or records.
    #[test]
    fn layer_2s_switch_values_survive_a_restart_apart_from_layer_1s() {
        let key = format!("values-two-{}", std::process::id());
        let on_2 = |mut dev: Ak820Max<Fake, FakeClock>| {
            dev.state.as_mut().unwrap().profile = 4;
            dev
        };
        let mut run1 = restarted(&key, &["8500", "9d03"]);
        run1.set("hall_actuation", &Value::KeyValue(60, 0.8))
            .unwrap();
        let mut run2 = on_2(restarted(&key, &["8504", "9d03"]));
        run2.set("hall2_release", &Value::KeyValue(60, 0.6))
            .unwrap();
        let mut run3 = on_2(restarted(&key, &["8504", "9d03"]));
        run3.recall_hall();
        let known = |hall: Vec<Option<HallKey>>| hall[60].map(|k| (k.actuation, k.release));
        assert_eq!(known(run3.host.hall_on(0)), Some((7, 28)));
        assert_eq!(known(run3.host.hall_on(4)), Some((18, 5)));
        run3.set("hall2_rt_press", &Value::KeyValue(60, 0.4))
            .unwrap();
        let sent = *run3
            .link
            .as_ref()
            .unwrap()
            .0
            .transport
            .frames
            .last()
            .unwrap();
        let record = [sent[0], sent[1], sent[4], sent[8], sent[9]];
        assert_eq!(record, [op::SET_HALL_KEY, 4, 18, 5, 4]);
        // a key mode can't be sent there, so one in the file is an unknown key
        let id = values_id(&key, 4);
        let tap = hall_text(&HallKey {
            mode: MOD_TAP,
            ..HALL_DEFAULT
        });
        crate::config::save_in(KEY_MODES, &id, &[("60".to_string(), tap)].into()).unwrap();
        assert_eq!(load_values(&key, 4)[60], None);
        run3.forget_hall();
        assert_eq!(
            [load_values(&key, 0)[60], load_values(&key, 4)[60]],
            [None; 2]
        );
    }

    /// #429: after a SET that failed, the next change builds on the values before it.
    #[test]
    fn a_keys_other_switch_values_survive_a_failed_change() {
        let mut dev = sim_reopening(vec![
            Some(vec!["8500", "9d03", "8500", "9d03"]),
            Some(vec!["8500", "9d03"]),
        ]);
        dev.set("hall_actuation", &Value::KeyValue(60, 0.8))
            .unwrap();
        FAIL_SET.set(Some(op::SET_HALL_KEY));
        let failed = dev.set("hall_release", &Value::KeyValue(60, 0.6));
        FAIL_SET.set(None);
        assert!(failed.is_err());
        assert_eq!(dev.host.hall[60], None);
        dev.set("hall_rt_press", &Value::KeyValue(60, 0.4)).unwrap();
        let r = *dev
            .link
            .as_ref()
            .unwrap()
            .0
            .transport
            .frames
            .last()
            .unwrap();
        assert_eq!((r[0], r[4], r[8], r[9]), (op::SET_HALL_KEY, 7, 28, 4));
    }

    /// #429: a mode the marks don't confirm is never sent again, but the key's other values are
    /// kept when its Key mode is picked.
    #[test]
    fn a_remembered_mode_counts_only_with_its_mark() {
        let key = format!("confirmed-{}", std::process::id());
        let record = HallKey {
            mode: MOD_TAP,
            actuation: 7,
            mod_tap: 30,
            ..HALL_DEFAULT
        };
        let mark = |mode, landed| {
            restarted(&key, &[])
                .mark(60, Mark { mode, landed })
                .unwrap()
        };
        let frame = |dev: &Ak820Max<Fake, FakeClock>| {
            let r = *dev
                .link
                .as_ref()
                .unwrap()
                .0
                .transport
                .frames
                .last()
                .unwrap();
            (r[0], r[3], r[4], r[16])
        };
        mark(MOD_TAP, true);
        restarted(&key, &[]).keep_hall(0, 60, record);
        // confirmed: the whole record goes on
        let mut dev = restarted(&key, &["8500", "9d03"]);
        dev.set("hall_rt_press", &Value::KeyValue(60, 0.4)).unwrap();
        assert_eq!(frame(&dev), (op::SET_HALL_KEY, MOD_TAP, 7, 30));
        // in doubt: refused and not shown, with the hold time that picking the mode sends
        mark(MOD_TAP, false);
        let mut dev = restarted(&key, &[]);
        let e = dev.set("hall_actuation", &Value::KeyValue(60, 1.5));
        assert!(e.unwrap_err().to_string().contains("starts from 300 ms"));
        assert_eq!(dev.host.hall_key(60), None);
        let mut replies = vec!["8500", "9d03"];
        for _ in 0..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = restarted(&key, &replies);
        dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap();
        assert_eq!(frame(&dev), (op::SET_HALL_KEY, MOD_TAP, 7, 30));
        // 1.2.0 set the key to Normal, which clears the mark and leaves the record
        mark(0, true);
        let mut dev = restarted(&key, &["8500", "9d03"]);
        dev.set("hall_rt_press", &Value::KeyValue(60, 0.5)).unwrap();
        assert_eq!(frame(&dev), (op::SET_HALL_KEY, 0, 7, 30));
    }

    /// #475: after a restart every per-key control shows the remembered value.
    #[test]
    fn every_remembered_switch_value_is_shown_after_a_restart() {
        let key = format!("shown-{}", std::process::id());
        let record = |mode| HallKey {
            mode,
            actuation: 7,
            release: 5,
            rt_press: 4,
            rt_release: 3,
            mod_tap: 30,
            dks_start: 9,
            ..HALL_DEFAULT
        };
        for (slot, mode) in [(60, MOD_TAP), (62, DKS)] {
            let mut run1 = restarted(&key, &[]);
            run1.mark(slot, Mark { mode, landed: true }).unwrap();
            run1.keep_hall(0, slot, record(mode));
        }
        let mut run2 = restarted(&key, &[]);
        let state = run2.state.clone().unwrap();
        let shown: Vec<_> = run2
            .assemble("1.13", &state)
            .into_iter()
            .filter_map(|c| match c.kind {
                Kind::PerKeyValue { values, .. } => {
                    assert!(values[61].is_nan(), "{}: never set", c.id);
                    Some((c.id, [values[60], values[62]].map(|v| format!("{v:.1}"))))
                }
                _ => None,
            })
            .collect();
        let want = [
            ("hall_mode", ["4.0", "5.0"]),
            ("hall_mt_time", ["300.0", "300.0"]),
            ("hall_dks_start", ["NaN", "1.1"]), // only a DKS key has one
            ("hall_actuation", ["0.8", "0.8"]),
            ("hall_release", ["0.6", "0.6"]),
            ("hall_rt_press", ["0.4", "0.4"]),
            ("hall_rt_release", ["0.3", "0.3"]),
        ];
        assert_eq!(
            shown,
            want.map(|(id, v)| (id.to_string(), v.map(String::from)))
        );
    }

    /// The marks that 1.1.0 and 1.2.0 left name a key's mode, without its other values: Key mode
    /// shows it, those stay unknown, and changing one is still refused (#1122).
    #[test]
    fn a_mode_known_only_by_its_mark_is_shown() {
        let key = format!("marks-{}", std::process::id());
        let mut old = restarted(&key, &[]);
        for (slot, mode, landed) in [(8, MOD_TAP, true), (9, DKS, true), (15, DKS, false)] {
            old.mark(slot, Mark { mode, landed }).unwrap();
        }
        let mut dev = restarted(&key, &[]);
        let state = dev.state.clone().unwrap();
        let shown = |dev: &mut Ak820Max<Fake, FakeClock>, state: &State, id: &str| {
            let controls = dev.assemble("", state);
            let kind = &controls.iter().find(|c| c.id == id).unwrap().kind;
            let Kind::PerKeyValue { values, .. } = kind else {
                unreachable!()
            };
            [8, 9, 15, 16].map(|slot| Some(values[slot]).filter(|v| !v.is_nan()))
        };
        let modes = [Some(4.0), Some(5.0), None, None];
        assert_eq!(shown(&mut dev, &state, "hall_mode"), modes);
        assert_eq!(shown(&mut dev, &state, "hall_actuation"), [None; 4]);
        let e = dev.set("hall_actuation", &Value::KeyValue(8, 1.5));
        assert!(e.unwrap_err().to_string().contains("was set to Mod-tap"));
        // the DKS grid gives the same reason, but only for a key marked DKS (#1168)
        let set_dks = "set the key's mode to DKS (in the Custom preset) first";
        let again = "and its grid isn't known any more: pick its Key mode again first (the grid \
                     then starts from the starting grid)";
        let was = format!("The \"A\" key was set to DKS before, {again}");
        let may = format!("The \"S\" key may be in DKS, {again}");
        for (slot, preset, why) in [
            (9, "9d03", &*was),
            (15, "9d03", &*may),
            (8, "9d03", set_dks),
            (16, "9d03", set_dks),
            (9, "9d00", set_dks),
        ] {
            let mut dev = restarted(&key, &["8500", preset]);
            let i = KEYS.iter().position(|k| k.led_index == slot).unwrap();
            let grid = Value::KeyGrid(i, dks_cells([0x2F, 0x01, 0, 0]));
            assert_eq!(dev.set("hall_dks", &grid).unwrap_err().to_string(), why);
            assert!(sim_sets(&dev).is_empty());
        }
        let mut two = state.clone();
        two.profile = 4;
        assert_eq!(shown(&mut dev, &two, "hall2_mode"), [None; 4], "layer 2");
    }

    /// #429: the DKS grid can be changed after a restart, from the one set before.
    #[test]
    fn a_dks_grid_survives_a_restart() {
        let key = format!("grid-{}", std::process::id());
        let landed = Mark {
            mode: DKS,
            landed: true,
        };
        restarted(&key, &[]).mark(60, landed).unwrap();
        let record = HallKey {
            mode: DKS,
            actuation: 7,
            dks_start: 9,
            dks_maps: DKS_SEED,
            ..HALL_DEFAULT
        };
        restarted(&key, &[]).keep_hall(0, 60, record);
        let mut dev = restarted(&key, &["8500", "9d03"]);
        let i = KEYS.iter().position(|k| k.led_index == 60).unwrap();
        let grid = dks_cells([0x2F, 0x01, 0, 0]);
        dev.set("hall_dks", &Value::KeyGrid(i, grid)).unwrap();
        let r = *dev
            .link
            .as_ref()
            .unwrap()
            .0
            .transport
            .frames
            .last()
            .unwrap();
        assert_eq!((r[3], r[4], r[11]), (DKS, 7, 9));
        assert_eq!(r[12..16], [0x2F, 0x01, 0, 0]);
    }

    /// #429: a change that landed but can't be remembered is told, and saved with the next one.
    #[test]
    fn switch_values_that_cant_be_saved_are_told() {
        let mut dev = sim_with_layers(&[]);
        // no section can have this name, so its save fails
        let good = std::mem::replace(&mut dev.modes_key, "bad]".into());
        dev.keep_hall(0, 60, HALL_DEFAULT);
        assert!(crate::config::notices().contains("can't remember them"));
        crate::config::dismiss_unsaved(&values_id("bad]", 0));
        dev.modes_key = good;
        dev.keep_hall(0, 61, HALL_DEFAULT);
        let saved = load_values(&dev.modes_key, 0);
        assert_eq!(
            (saved[60], saved[61]),
            (Some(HALL_DEFAULT), Some(HALL_DEFAULT))
        );
    }

    /// #571: a save keeps every landed record that isn't saved yet, also one whose next change
    /// failed, and nothing else: with two boards the older value would replace the newer one.
    #[test]
    fn a_save_writes_just_what_isnt_saved_yet() {
        let key = format!("unsaved-{}", std::process::id());
        let at = |actuation| HallKey {
            actuation,
            ..HALL_DEFAULT
        };
        for profile in [0, 4] {
            let mut a = restarted(&key, &[]);
            // no section can have this name, so its save fails
            a.modes_key = "bad]unsaved".into();
            a.keep_hall(profile, 60, at(7));
            crate::config::dismiss_unsaved(&values_id("bad]unsaved", profile));
            a.modes_key = key.clone();
            // F10's next change failed
            a.host.hall[60] = None;
            a.host.hall2[60] = None;
            a.keep_hall(profile, 61, at(8));
            let saved = || {
                let v = load_values(&key, profile);
                [60, 61, 62].map(|s| v[s].map(|k| k.actuation))
            };
            assert_eq!(saved(), [Some(7), Some(8), None], "layer {profile}");
            let mut b = restarted(&key, &[]);
            b.keep_hall(profile, 61, at(9));
            a.keep_hall(profile, 62, at(10));
            assert_eq!(saved(), [Some(7), Some(9), Some(10)], "layer {profile}");
        }
    }

    /// #570: with an unreadable file, a key's other values on layer 2 aren't known either.
    #[test]
    fn a_layer_2_change_needs_the_keys_other_values() {
        let key = format!("bad-marks-2-{}", std::process::id());
        let bad = [("60".to_string(), "zz".to_string())].into_iter().collect();
        crate::config::save_in(KEY_MODES, &key, &bad).unwrap();
        let mut dev = sim_layer2(&["8504", "9d03"]);
        dev.link().unwrap();
        dev.modes_key = key;
        dev.marks = None;
        let e = dev.set("hall2_release", &Value::KeyValue(60, 0.6));
        let e = e.unwrap_err().to_string();
        assert!(e.contains("60=zz") && e.contains(".bak"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        // known since this start: goes on
        dev.host.hall2[60] = Some(HALL_DEFAULT);
        dev.set("hall2_release", &Value::KeyValue(60, 0.6)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY]);
    }

    #[test]
    fn a_dks_key_from_an_earlier_run_blocks_fn_and_takes_its_rows() {
        let key = format!("dks-restart-{}", std::process::id());
        let mut replies = vec!["8500", "9d03"];
        for _ in 0..=3 {
            replies.extend(page_reads(""));
        }
        let mut run1 = restarted(&key, &replies);
        run1.set("hall_mode", &Value::KeyValue(60, 5.0)).unwrap();
        assert_eq!(
            load_marks(&key).unwrap()[60],
            Mark {
                mode: DKS,
                landed: true
            }
        );
        assert!(fn_remap_refused(&mut restarted(&key, &[])));
        // DKS action 3 (layer 2) on that key, known from the mark alone
        let written = format!("{}00002c00", "0".repeat(96));
        let mut replies = Vec::new();
        replies.extend(page_reads("")); // pre-read
        replies.extend(page_reads(&written)); // read-back
        let mut run2 = restarted(&key, &replies);
        assert_eq!(run2.host.hall[60], None);
        run2.stored.layers[Layer::Dks3.index()] = Some([[0; 4]; 128]);
        std::fs::create_dir_all(run2.backup_dir.as_ref().unwrap()).unwrap();
        let i = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        run2.set(
            "keymap_1_dks3",
            &Value::Action(i, Action::Keys(vec![0x0007_002C])),
        )
        .unwrap();
        assert_eq!(sim_sets(&run2), [op::SET_KEY_SLOT]);
        let _ = std::fs::remove_dir_all(run2.backup_dir.clone().unwrap());
    }

    #[test]
    fn unreadable_marks_count_every_key_as_maybe_advanced() {
        let key = format!("bad-marks-{}", std::process::id());
        for (slot, mode) in [("60", "zz"), ("60", "01"), ("200", "04"), ("x", "04")] {
            let saved = [(slot.to_string(), mode.to_string())].into_iter().collect();
            crate::config::save_in(KEY_MODES, &key, &saved).unwrap();
            assert_eq!(load_marks(&key), None, "{slot}={mode}");
        }
        let mut dev = restarted(&key, &[]);
        assert!(fn_remap_refused(&mut dev));
        let k = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        let fn_named = dev.actions.decode([0x0A, 0x01, 0, 0], Layer::Base1, 60);
        let e = dev
            .set("keymap_1", &Value::Action(k, fn_named))
            .unwrap_err()
            .to_string();
        assert!(e.contains(".bak") && !e.contains("Normal"), "{e}");
        assert!(
            e.starts_with("the key-mode marks file can't be read") && e.contains("x=04"),
            "{e}"
        );
        // nor a change that would send Normal to a key it can't tell
        let e = dev
            .set("hall_actuation", &Value::KeyValue(60, 1.5))
            .unwrap_err();
        assert!(e.to_string().contains(".bak"), "{e}");
        assert!(
            dev.mark(60, Mark::default()).is_err(),
            "no save over a record it can't read"
        );
        // through set(): a mode change is refused when its mark can't be saved, nothing sent
        let mut replies = vec!["8500", "9d03"];
        for _ in 0..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = restarted(&key, &replies);
        let e = dev.set("hall_mode", &Value::KeyValue(60, 2.0)).unwrap_err();
        assert!(e.to_string().contains(".bak"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        // the page says so too (#835)
        let custom = State {
            hall_preset: CUSTOM_PRESET,
            ..captured_state()
        };
        let note = |dev: &mut Ak820Max<Fake, FakeClock>| {
            let controls = dev.assemble("1.13", &custom);
            match &controls.iter().find(|c| c.id == "hall_note").unwrap().kind {
                Kind::Readout(text) => text.clone(),
                k => panic!("{k:?}"),
            }
        };
        let unknown = "Unknown: fix key-modes.conf or restore its .bak";
        assert_eq!(note(&mut dev), unknown);
        // fixed: the next refresh reads it again, no change needed
        crate::config::save_in(KEY_MODES, &key, &Default::default()).unwrap();
        assert_eq!(note(&mut dev), "As last set here");
        assert_eq!(dev.marks, Some([Mark::default(); 128]));
        // and so does the next set()
        let mut dev = restarted(&key, &["8500", "9d03"]);
        dev.marks = None;
        dev.set("hall_actuation", &Value::KeyValue(60, 1.5))
            .unwrap();
        assert_eq!(note(&mut dev), "As last set here");
        assert_eq!(dev.marks, Some([Mark::default(); 128]));
        // two boards (or two runs) on one section keep each other's marks
        let shared = format!("two-boards-{}", std::process::id());
        let (mut a, mut b) = (restarted(&shared, &[]), restarted(&shared, &[]));
        let m = Mark {
            mode: 0x04,
            landed: true,
        };
        a.mark(60, m).unwrap();
        b.mark(61, m).unwrap();
        let both = load_marks(&shared).unwrap();
        assert_eq!((both[60], both[61]), (m, m));
        // a missing section: never set
        assert_eq!(load_marks("never-saved"), Some([Mark::default(); 128]));
        // the section is the model's, whatever the port
        let open = || Box::new(|| Err(io::Error::other("no device"))) as _;
        let now = Now::default();
        let a = Ak820Max::<Fake, FakeClock>::new("p1".into(), open(), FakeClock(now.clone()));
        let b = Ak820Max::<Fake, FakeClock>::new("p2".into(), open(), FakeClock(now));
        assert_eq!(
            (a.modes_key.as_str(), b.modes_key.as_str()),
            (KEY_MODES_ID, KEY_MODES_ID)
        );
    }

    #[test]
    fn normal_empties_the_rows_it_may_write() {
        // Esc and Fn: only Normal or rapid trigger, never a layer read or a row write
        for slot in [0usize, 65] {
            let mut dev = sim_with_layers(&["8500", "9d03"]);
            // any other in the same words as for a key set to Fn, so one answer fits both (#835)
            let e =
                sim_with_layers(&["8500", "9d03"]).set("hall_mode", &Value::KeyValue(slot, 4.0));
            assert_eq!(e.unwrap_err().to_string(), fn_keeps_normal().to_string());
            dev.set("hall_mode", &Value::KeyValue(slot, 0.0)).unwrap();
            assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY], "slot {slot}");
            assert!(page_requests(&dev).is_empty());
        }
        // a key with DKS rows in layers 1 and 2: Normal empties both, then sends the record
        let bound = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&bound));
        replies.extend(page_reads(&bound));
        replies.extend(page_reads(&bound));
        replies.extend(page_reads(""));
        for _ in 0..2 {
            replies.extend(page_reads(&bound)); // pre-read
            replies.extend(page_reads("")); // read-back: emptied
        }
        let mut dev = sim_with_layers(&replies);
        let mut rows = [[0u8; 4]; 128];
        rows[60] = [0, 0, 0x43, 0];
        dev.stored.layers[Layer::Tap1.index()] = Some(rows);
        dev.stored.layers[Layer::Dks3.index()] = Some(rows);
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        dev.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap();
        assert_eq!(
            sim_sets(&dev),
            [op::SET_KEY_SLOT, op::SET_KEY_SLOT, op::SET_HALL_KEY]
        );
        let _ = std::fs::remove_dir_all(dev.backup_dir.clone().unwrap());
    }

    /// A simulated keyboard with every layer and macro loaded and a scratch reset folder.
    fn sim_loaded(replies: &[&str]) -> Ak820Max<Fake, FakeClock> {
        let mut dev = sim_with_layers(replies);
        for layer in Layer::ALL {
            dev.stored.layers[layer.index()].get_or_insert([[0; 4]; 128]);
        }
        dev.stored.macros = vec![Some(vec![0; MACRO_BYTES]); usize::from(MACRO_SLOTS)];
        dev
    }

    /// A data folder of its own for each simulated keyboard, so no test reads or writes the
    /// user's backups, or sees another test's.
    fn scratch_root() -> std::path::PathBuf {
        static ROOTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = ROOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("rgbgui-test-data-{}-{n}", std::process::id()))
    }

    #[test]
    fn the_factory_reset_has_one_path_and_one_frame() {
        let mut l = link(&[]);
        l.factory_reset().unwrap();
        let frame = l.transport.frames[0];
        assert_eq!(&frame[..8], &hex("02000000000000fd")[..8]);
        assert!(frame[8..].iter().all(|b| *b == 0));
        let sent = l.transport.log[0].0;
        assert!(l.pacing.quiet_until >= sent + RESET_QUIET);
        // every other path refuses it, and its never-send neighbours 01 and 03
        let denied = |r: io::Result<()>| r.unwrap_err().kind() == io::ErrorKind::PermissionDenied;
        for opcode in [0x01, op::FACTORY_RESET, 0x03] {
            let r = packet(opcode, &[]);
            assert!(
                denied(l.write(&r)) && denied(l.write_pages(&[r])),
                "{opcode:#04x}"
            );
            assert_eq!(
                l.query(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        assert_eq!(l.transport.frames.len(), 1);
    }

    /// #585: the first change after a reset comes before the page was read again.
    #[test]
    fn the_first_change_after_a_reset_reads_the_state_first() {
        // the state, then the options as they are before the change: Win lock on
        let mut replies = PASS.to_vec();
        replies.push("8600010000000078");
        let mut dev = sim_reopening(vec![Some(replies)]);
        // as the reset leaves it
        dev.state = None;
        dev.reset_until = Some(dev.clock.now() + RESET_QUIET);
        let off = Value::Bool(false);
        let e = dev.set("backlight", &off).unwrap_err();
        assert_eq!(e.to_string(), "the keyboard is resetting");
        dev.clock.0.set(dev.clock.0.get() + RESET_QUIET);
        dev.set("backlight", &off).unwrap();
        assert_eq!(last_set(&dev, op::SET_KBOPTION)[..5], [6, 0, 0x11, 0, 0]);
    }

    /// The replies to a reset's own read of every layer and macro: `page3` is layer 1's page
    /// with F10 (slots 48 to 63), `macro1` macro 1's first page, and the rest is empty.
    fn fresh_load<'a>(page3: &'a str, macro1: &'a str) -> Vec<&'a str> {
        let mut r = Vec::new();
        for layer in Layer::ALL {
            r.push("80010d");
            for page in 0..KEYMAP_PAGES {
                let shown = layer == Layer::Base1 && page == 3;
                r.extend([if shown { page3 } else { "" }; 2]);
            }
        }
        r.extend(page_reads(macro1));
        if !macro1.is_empty() {
            r.push("80010d");
            r.extend([""; 6]);
        }
        for _ in 1..MACRO_SLOTS {
            r.extend(page_reads(""));
        }
        r
    }

    /// The replies to one read of layers 5..7, each with its first page.
    fn extra_layers(firsts: [&str; 3]) -> Vec<&str> {
        let layer = |first| {
            let mut r = vec!["80010d", first, first]; // one sentinel, then each page twice
            r.extend(["", ""].repeat(usize::from(KEYMAP_PAGES) - 1));
            r
        };
        firsts.into_iter().flat_map(layer).collect()
    }

    /// #1063: raw pages don't say whose they are. Another program's empty ones, read at the same
    /// time, must not stand in the backup for what the reset erases.
    #[test]
    fn a_reset_refuses_a_backup_that_reads_empty_all_at_once() {
        let mut empty = fresh_load("", ""); // F10 is loaded on layer 1
        empty.extend(PASS);
        empty.extend(extra_layers([""; 3]).repeat(2));
        let mut extra = restore_reads();
        extra.extend(extra_layers(["", "", "00000600"]));
        extra.extend(extra_layers([""; 3]));
        let picture = |colors: [Rgb; 2]| {
            let mut r = fresh_load(F10_PAGE, "");
            r.push("870d020402b4b4b4");
            r.extend(&PASS[1..]);
            r.extend(extra_layers([""; 3]).repeat(2));
            let mut r: Vec<Report> = r.into_iter().map(hex).collect();
            r.extend(colors.into_iter().flat_map(stored_picture));
            r
        };
        for (what, replies) in [
            (
                "the keymap or a macro",
                empty.into_iter().map(hex).collect(),
            ),
            ("the extra key layers", extra.into_iter().map(hex).collect()),
            ("the picture", picture([[7; 3], [0; 3]])),
        ] {
            let mut dev = sim_loaded(&[]);
            dev.link.as_mut().unwrap().0.transport.replies = replies;
            let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
            assert!(e.to_string().starts_with(what), "{e}");
            assert!(is_refusal(&e));
            let after = dev.pacing.last_transfer + RESET_QUIET;
            assert_ne!(dev.pacing.quiet_until, after, "no reset went out");
            assert!(latest_reset_backup(&dev.reset_root).is_none());
        }
    }

    #[test]
    fn a_factory_reset_backs_up_first_and_waits_for_a_full_load() {
        // still loading: refused before anything is read or sent
        let mut dev = sim_with_layers(&[]);
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("still loading"), "{e}");
        assert!(is_refusal(&e));
        assert!(sim_sets(&dev).is_empty());
        // loaded: every layer and macro again, the state, layers 5..7 twice, the backup, then the
        // reset; every cache goes. Another program changed F11 and macro 1 since the page loaded
        // them, so the first try only shows them (#1063)
        let f11 = format!("{}0000430000004400", "0".repeat(96));
        let mut replies = fresh_load(&f11, "01000400");
        replies.extend(PASS);
        replies.extend(extra_layers(["00000400", "00000500", "00000600"])); // A, B, C at slot 0
        replies.extend(extra_layers(["00000400", "00000500", "00000600"]));
        replies.extend(replies.clone());
        let mut dev = sim_loaded(&replies);
        dev.modes_key = format!("reset-values-{}", std::process::id());
        dev.keep_hall(0, 60, HALL_DEFAULT);
        dev.keep_hall(4, 60, HALL_DEFAULT);
        let tapped = Mark {
            mode: MOD_TAP,
            landed: true,
        };
        dev.mark(60, tapped).unwrap();
        for id in ["keys", "keys@2"] {
            dev.set(id, &Value::LedColor(5, [255, 0, 0])).unwrap();
        }
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("read differently"), "{e}");
        assert!(is_refusal(&e) && sim_sets(&dev).is_empty());
        assert!(latest_reset_backup(&dev.reset_root).is_none());
        let shown = dev.stored.layers[Layer::Base1.index()].unwrap();
        assert_eq!(shown[61], [0, 0, 0x44, 0], "the page shows it");
        dev.set("factory_reset", &Value::Trigger).unwrap();
        assert!(dev.link.is_none() && dev.state.is_none());
        assert_eq!(dev.host.edits.len(), 2, "painted, not applied: kept");
        assert_eq!(dev.host.picture[5], Some([255, 0, 0]));
        let known = |dev: &Ak820Max<Fake, FakeClock>| {
            let kept = [&load_values(&dev.modes_key, 0), &dev.values, &dev.host.hall];
            let two = [&load_values(&dev.modes_key, 4), &dev.host.hall_on(4)];
            (kept.map(|v| v[60].is_some()), two.map(|v| v[60].is_some()))
        };
        assert_eq!(
            known(&dev),
            ([false; 3], [false; 2]),
            "the old switch values (#429)"
        );
        assert_eq!(dev.host.hall_last[60], None);
        let none = Some([Mark::default(); 128]);
        assert_eq!([dev.marks, load_marks(&dev.modes_key)], [none; 2]);
        // only the reset's own path leaves this quiet, after the backup was saved
        assert_eq!(
            dev.pacing.quiet_until,
            dev.pacing.last_transfer + RESET_QUIET
        );
        assert_eq!(dev.stored.loaded(), (0, 0));
        let dir = latest_reset_backup(&dev.reset_root).expect("a backup");
        let backup = ResetBackup::load(&dir).unwrap();
        assert_eq!(backup.layers[Layer::Base1.index()][61], [0, 0, 0x44, 0]);
        assert_eq!(backup.macros[0][..4], hex("01000400")[..4]);
        let firsts: Vec<_> = backup.extra.iter().map(|m| m[0]).collect();
        assert_eq!(
            firsts,
            [[0, 0, 4, 0], [0, 0, 5, 0], [0, 0, 6, 0]],
            "layers 5..7 read"
        );
        assert_eq!(backup.macros.len(), usize::from(MACRO_SLOTS));
        let names: Vec<_> = backup.settings.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, SETTINGS);
        // the quiet was waited out, all of it, so the read that follows opens the keyboard again
        assert_eq!(dev.clock.now(), dev.pacing.last_transfer + RESET_QUIET);
        let e = dev.controls().err().unwrap(); // the sim can't be reopened
        assert_ne!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
        // the SET reports an error: the keyboard may have reset anyway
        let mut dev = sim_loaded(&replies);
        dev.modes_key = format!("reset-values-{}", std::process::id());
        dev.keep_hall(0, 60, HALL_DEFAULT);
        dev.keep_hall(4, 60, HALL_DEFAULT);
        dev.mark(60, tapped).unwrap();
        dev.set("factory_reset", &Value::Trigger).unwrap_err(); // shows what changed
        FAIL_SET.set(Some(op::FACTORY_RESET));
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        FAIL_SET.set(None);
        let text = e.to_string();
        assert!(text.contains("may have reset anyway"), "{text}");
        assert!(text.ends_with("\"Restore from backup\""), "{text}");
        assert!(!is_refusal(&e));
        assert_eq!(known(&dev), ([false; 3], [false; 2]));
        let kept = [dev.marks, load_marks(&dev.modes_key)];
        assert_eq!(kept.map(|m| m.unwrap()[60]), [tapped; 2], "maybe no reset");
        // no reopen until the quiet is over
        assert_eq!(dev.link().err().unwrap().kind(), io::ErrorKind::WouldBlock);
        dev.clock.0.set(dev.clock.0.get() + RESET_QUIET);
        assert_ne!(dev.link().err().unwrap().kind(), io::ErrorKind::WouldBlock);
        let _ = std::fs::remove_dir_all(&dev.reset_root);
        // a backup that can't be written refuses the reset: nothing sent
        let mut dev = sim_loaded(&replies);
        dev.modes_key = format!("reset-values-{}", std::process::id());
        dev.keep_hall(0, 60, HALL_DEFAULT);
        dev.keep_hall(4, 60, HALL_DEFAULT);
        let blocker = std::env::temp_dir().join(format!("rgbgui-test-rb-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        dev.set("factory_reset", &Value::Trigger).unwrap_err(); // shows what changed
        dev.reset_root = blocker.join("inside-a-file");
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(
            e.to_string().contains("inside-a-file/ak820max-reset-"),
            "{e}"
        );
        assert!(e.to_string().contains("so no reset was sent"), "{e}");
        assert!(sim_sets(&dev).is_empty() && dev.link.is_some());
        assert_eq!(known(&dev), ([true; 3], [true; 2]), "no reset went out");
        dev.forget_hall();
        let _ = dev.mark(60, Mark::default());
        let _ = std::fs::remove_file(blocker);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// A part the backup can't hold refuses the reset, nothing sent: lighting that doesn't
    /// encode (a music effect, 20), and in picture mode a picture that can't be read.
    #[test]
    fn a_reset_refuses_a_backup_with_a_part_missing() {
        let reads = |led| {
            let mut r = fresh_load(F10_PAGE, "");
            r.push(led);
            r.extend(&PASS[1..]);
            r.extend(extra_layers([""; 3]).repeat(2));
            r
        };
        let music = reads("8714020402b4b4b4");
        let mut dev = sim_loaded(&music);
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("lighting setting"), "{e}");
        assert!(is_refusal(&e));
        assert!(sim_sets(&dev).is_empty());
        assert!(latest_reset_backup(&dev.reset_root).is_none());
        // a part that saves but doesn't read back (a short macro blob): its folder goes too
        let mut short = backup_of(&captured_state());
        short.macros[0] = vec![0; 10];
        let root = scratch_root();
        let e = short
            .save_checked(&root.join(format!("{RESET_DIR}100")))
            .unwrap_err();
        assert!(e.to_string().contains("didn't read back whole"), "{e}");
        assert!(e.to_string().contains("macro-01.bin"), "{e}");
        assert!(latest_reset_backup(&root).is_none(), "removed");
        let _ = std::fs::remove_dir_all(root);
        // the keyboard stalls during the macros: the system's error alone would leave it open
        let mut dev = sim_loaded(&music);
        FAIL_SET.set(Some(op::GET_MACRO));
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        FAIL_SET.set(None);
        assert!(e.to_string().contains("(os error"), "{e}");
        assert!(e.to_string().contains("so no reset was sent"), "{e}");
        let after_reset = dev.pacing.last_transfer + RESET_QUIET;
        assert_ne!(dev.pacing.quiet_until, after_reset, "no reset went out");
        let picture = reads("870d020402b4b4b4"); // then no reply to the picture read
        let mut dev = sim_loaded(&picture);
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("so no reset was sent"), "{e}");
        assert!(dev.link.is_none(), "dropped, as for the other backup reads");
        assert!(latest_reset_backup(&dev.reset_root).is_none());
        assert_ne!(
            dev.pacing.quiet_until,
            dev.pacing.last_transfer + RESET_QUIET,
            "no reset went out"
        );
        // #327: the board went to picture 2 while picture 1 was read
        let mut dev = sim_loaded(&picture);
        let replies = &mut dev.link.as_mut().unwrap().0.transport.replies;
        replies.extend(stored_picture([7; 3]).repeat(2));
        replies.extend([hex(PICTURE_2)]);
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("changed during the backup"), "{e}");
        assert!(is_refusal(&e));
        let after = dev.pacing.last_transfer + RESET_QUIET;
        assert_ne!(dev.pacing.quiet_until, after, "no reset went out");
        assert!(latest_reset_backup(&dev.reset_root).is_none());
    }

    /// Each setting's frame rebuilds only from its own bytes and name: a changed opcode or
    /// checksum, or another setting's name, doesn't.
    #[test]
    fn settings_frames_rebuild_only_under_their_own_name() {
        let frames = settings_frames(&captured_state());
        for (name, frame) in &frames {
            let frame = frame.unwrap();
            assert_eq!(rebuild_setting(name, &frame), Some(frame), "{name}");
            let mut keymap = frame;
            keymap[0] = op::SET_KEY_SLOT;
            assert_ne!(rebuild_setting(name, &keymap), Some(keymap), "{name}");
            let mut sum = frame;
            let at = if *name == "lighting" { 8 } else { 7 };
            sum[at] ^= 1;
            assert_ne!(rebuild_setting(name, &sum), Some(sum), "{name}");
            for (other, _) in frames.iter().filter(|(n, _)| n != name) {
                assert_ne!(
                    rebuild_setting(other, &frame),
                    Some(frame),
                    "{name} as {other}"
                );
            }
        }
    }

    /// What a restore reads before it plans: every layer and macro, as the sim has them loaded,
    /// then the state.
    fn restore_reads() -> Vec<&'static str> {
        let mut r = fresh_load(F10_PAGE, "");
        r.extend(PASS);
        r
    }

    /// Layer 1's page with F10 (slots 48 to 63).
    const F10_PAGE: &str = concat!(
        "000000000000000000000000000000000000000000000000",
        "000000000000000000000000000000000000000000000000",
        "00004300"
    );

    /// The keys and macros are compared with the board, not with what the page loaded: another
    /// program changed F10 and emptied macro 1 since, and both come back.
    #[test]
    fn a_restore_compares_with_the_board_as_it_is_now() {
        let press = [Step::Key {
            usage: 0x0007_0004,
            down: true,
        }];
        let blob = encode_macro_steps(1, &press).unwrap();
        let good = to_hex(&blob);
        let mut backup = backup_of(&captured_state());
        backup.layers[Layer::Base1.index()][60] = [0, 0, 0x43, 0];
        backup.macros[0][..blob.len()].copy_from_slice(&blob);
        let changed = F10_PAGE.replace("43", "44");
        let mut replies = fresh_load(&changed, "");
        replies.extend(PASS);
        replies.extend(page_reads(&changed)); // before the key's write, and after it
        replies.extend(page_reads(F10_PAGE));
        for page in ["", &good, "", "", ""] {
            replies.extend(page_reads(page)); // the macro before its write, and after it
        }
        let mut dev = sim_loaded(&replies);
        dev.stored.macros[0] = Some(backup.macros[0].clone()); // as the backup, like F10
        let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
        backup.save(&dir).unwrap();
        dev.set("factory_restore", &Value::Trigger).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT, op::SET_MACRO]);
        assert_eq!(dev.restore_note, "Changes restored: 2");
        // the read breaks off: nothing written, no mark
        std::fs::remove_file(dir.join(RESTORED)).unwrap();
        let mut dev2 = sim_loaded(&replies[..50]);
        dev2.reset_root = dev.reset_root.clone();
        assert!(dev2.set("factory_restore", &Value::Trigger).is_err());
        assert!(dev2.link.is_none() && !dir.join(RESTORED).exists());
        assert_eq!(dev2.restore_note, "Stopped; changes restored: 0");
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    /// A restore's keymap writes pass write_slot's Fn guard: F10 = Fn in the backup, onto a
    /// key marked as maybe in mod-tap, is refused and counted, with nothing sent.
    #[test]
    fn a_restore_refuses_fn_onto_a_key_that_may_latch() {
        let mut dev = sim_loaded(&restore_reads());
        dev.modes_key = format!("restore-fn-{}", std::process::id());
        let tentative = Mark {
            mode: MOD_TAP,
            landed: false,
        };
        dev.mark(60, tentative).unwrap();
        let mut backup = backup_of(&captured_state());
        backup.layers[Layer::Base1.index()][60] = [0x0A, 0x01, 0, 0];
        backup
            .save(&dev.reset_root.join(format!("{RESET_DIR}100")))
            .unwrap();
        dev.set("factory_restore", &Value::Trigger).unwrap();
        assert_eq!(dev.restore_note, "Changes restored: 0, refused: 1");
        // the knob has no key label
        let knob = RestoreWrite::Slot(Layer::Base1, 53, [9, 2, 0, 0]);
        assert_eq!(restore_item(&knob), "Knob (Layer 1)");
        assert!(sim_sets(&dev).is_empty());
        let _ = dev.mark(60, Mark::default());
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    /// restore() end to end on the sim. A damaged backup sends nothing; a whole one writes what
    /// differs, counts a guard's refusal and names everything it leaves out, in the readout
    /// and in not-restored.txt; an error from the board stops it, and the note says where.
    #[test]
    fn a_restore_writes_counts_and_names_what_it_leaves_out() {
        let state = captured_state();
        let mut was = state.clone();
        was.debounce = state.debounce + 1;
        let mut backup = ResetBackup {
            settings: settings_frames(&was)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect(),
            ..backup_of(&state)
        };
        backup.layers[Layer::Base1.index()][60] = [0x0A, 0x01, 0, 0]; // Fn, refused below
        backup.layers[Layer::Tap1.index()][60] = [0, 0, 0x43, 0]; // a key-mode row
        backup.macros[3][..4].copy_from_slice(&hex("0100ee80")[..4]); // unreadable
        let mut dev = sim_loaded(&restore_reads());
        dev.modes_key = format!("restore-left-{}", std::process::id());
        let tentative = Mark {
            mode: MOD_TAP,
            landed: false,
        };
        dev.mark(60, tentative).unwrap();
        let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
        // damaged: refused before anything is read or sent
        backup.save(&dir).unwrap();
        std::fs::write(dir.join("settings.txt"), "").unwrap();
        let e = dev.set("factory_restore", &Value::Trigger).unwrap_err();
        assert!(is_refusal(&e), "{e}");
        let e = e.to_string();
        assert!(
            e.contains("settings.txt is missing or damaged, so nothing was restored"),
            "{e}"
        );
        assert!(e.contains("move that folder elsewhere"), "{e}");
        assert!(sim_sets(&dev).is_empty() && dev.restore_note.is_empty());
        // whole: the debounce goes, Fn is refused, and three items are left out
        std::fs::remove_dir_all(&dir).unwrap();
        backup.save(&dir).unwrap();
        dev.set("factory_restore", &Value::Trigger).unwrap();
        assert!(dir.join(RESTORED).exists(), "ran to the end");
        assert_eq!(dev.restore_note, "Changes restored: 1, refused: 1");
        assert_eq!(sim_sets(&dev), [op::SET_DEBOUNCE]);
        let left = "the extra actions of mod-tap and DKS keys, macro 4, F10 (Layer 1)";
        assert_eq!(dev.restore_left, left);
        let listed = std::fs::read_to_string(dir.join(NOT_RESTORED)).unwrap();
        assert_eq!(listed, left.replace(", ", "\n") + "\n");
        let shown = |dev: &mut Ak820Max<Fake, FakeClock>, id: &str| {
            let c = reset_controls(true, Some(&dir), &dev.restore_note, &dev.restore_left);
            c.into_iter().find(|c| c.id == id).map(|c| c.kind)
        };
        assert_eq!(
            shown(&mut dev, "restore_left"),
            Some(Kind::Readout(left.into()))
        );
        // a key the board doesn't verify stops it, after the debounce, and says so
        let _ = dev.mark(60, Mark::default());
        backup.layers[Layer::Base1.index()][60] = [0, 0, 0x44, 0]; // F11: no reply to verify
        std::fs::remove_dir_all(&dir).unwrap();
        backup.save(&dir).unwrap();
        let mut dev2 = sim_loaded(&restore_reads());
        dev2.reset_root = dev.reset_root.clone();
        std::fs::create_dir_all(dev2.backup_dir.as_ref().unwrap()).unwrap();
        let e = dev2.set("factory_restore", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("no more replies"), "{e}");
        assert_eq!(dev2.restore_note, "Stopped; changes restored: 1");
        assert!(dev2.restore_left.is_empty());
        assert!(!dir.join(RESTORED).exists(), "stopped: not marked");
        // the key's page isn't as loaded: refused, but after the debounce, so not "Not changed"
        let mut replies = restore_reads();
        let changed = format!("{}0000040000000000", "0".repeat(88)); // slot 59 now holds A
        replies.extend(page_reads(&changed));
        let mut changed = sim_loaded(&replies);
        changed.reset_root = dev.reset_root.clone();
        let e = changed.set("factory_restore", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("changed on the keyboard"), "{e}");
        assert_eq!(changed.restore_note, "Stopped; changes restored: 1");
        assert!(!is_refusal(&e));
        // only rows it can't put back: no write, and never "Nothing differs"
        let mut rows = backup_of(&state);
        rows.layers[Layer::Base1.index()][60] = [0, 0, 0x43, 0]; // as the sim's F10
        rows.layers[Layer::Tap1.index()][60] = [0, 0, 0x43, 0];
        std::fs::remove_dir_all(&dir).unwrap();
        rows.save(&dir).unwrap();
        let mut dev3 = sim_loaded(&restore_reads());
        dev3.reset_root = dev.reset_root.clone();
        dev3.set("factory_restore", &Value::Trigger).unwrap();
        assert_eq!(dev3.restore_note, "Changes restored: 0");
        assert_eq!(
            dev3.restore_left,
            "the extra actions of mod-tap and DKS keys"
        );
        // only the mark can't be written: not the system's error alone
        std::fs::remove_file(dir.join(RESTORED)).unwrap();
        std::fs::create_dir(dir.join(RESTORED)).unwrap();
        let mut dev4 = sim_loaded(&restore_reads());
        dev4.reset_root = dev.reset_root.clone();
        let e = dev4.set("factory_restore", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("the restore is done, but"), "{e}");
        assert_eq!(dev4.restore_note, "Changes restored: 0");
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    /// A macro the board keeps differently (a very long one, say) is named, and what comes after
    /// it is still restored, so the backup counts as restored; an unread one stops the restore.
    #[test]
    fn a_macro_that_reads_back_different_doesnt_stop_the_restore() {
        let press = [Step::Key {
            usage: 0x0007_0004,
            down: true,
        }];
        let blob = encode_macro_steps(1, &press).unwrap();
        let good = to_hex(&blob);
        let mut backup = backup_of(&captured_state());
        backup.layers[Layer::Base1.index()][60] = [0, 0, 0x43, 0]; // as the sim's F10
        for slot in [3, 5] {
            backup.macros[slot][..blob.len()].copy_from_slice(&blob);
        }
        let run = |shown: &[&str]| {
            let mut replies = restore_reads();
            for page in shown {
                replies.extend(page_reads("")); // the slot before the write, empty
                for page in [*page, "", "", ""] {
                    replies.extend(page_reads(page));
                }
            }
            let mut dev = sim_loaded(&replies);
            let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
            backup.save(&dir).unwrap();
            let r = dev.set("factory_restore", &Value::Trigger);
            let restored = dir.join(RESTORED).exists();
            let _ = std::fs::remove_dir_all(&dev.reset_root);
            (r.is_ok(), restored, dev)
        };
        let (ok, restored, dev) = run(&["", &good]);
        assert!(ok && restored);
        assert_eq!(sim_sets(&dev), [op::SET_MACRO; 2]);
        assert_eq!(dev.restore_note, "Changes restored: 1, refused: 1");
        assert_eq!(dev.restore_left, "macro 4 (reads back different)");
        let (ok, restored, dev) = run(&[]); // no reply
        assert!(!ok && !restored);
        assert_eq!(dev.restore_note, "Stopped; changes restored: 0");
    }

    /// #588: so is a key the board doesn't keep.
    #[test]
    fn a_key_the_keyboard_doesnt_keep_doesnt_stop_the_restore() {
        let press = [Step::Key {
            usage: 0x0007_0004,
            down: true,
        }];
        let blob = encode_macro_steps(1, &press).unwrap();
        let good = to_hex(&blob);
        let mut backup = backup_of(&captured_state());
        backup.layers[Layer::Base1.index()][60] = [0, 0, 0x44, 0];
        backup.macros[3][..blob.len()].copy_from_slice(&blob);
        let mut replies = restore_reads();
        for page in [F10_PAGE, F10_PAGE, "", &good, "", "", ""] {
            replies.extend(page_reads(page)); // F10 before and after, then macro 4
        }
        let mut dev = sim_loaded(&replies);
        let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
        backup.save(&dir).unwrap();
        let done = dev.set("factory_restore", &Value::Trigger);
        let restored = dir.join(RESTORED).exists();
        let _ = std::fs::remove_dir_all(&dev.reset_root);
        done.unwrap();
        assert!(restored);
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT, op::SET_MACRO]);
        assert_eq!(dev.restore_note, "Changes restored: 1, refused: 1");
        assert_eq!(dev.restore_left, "F10 (Layer 1) (reads back different)");
    }

    /// The restore reads the picture back after the lighting frame that shows it: the same one
    /// isn't uploaded; one that differs is, and the page shows it under the colours painted but
    /// not applied, which stay; a picture that can't be read stops the restore.
    #[test]
    fn a_restored_picture_goes_only_when_read_and_different() {
        let state = captured_state();
        let mut shown = state.clone();
        shown.led.mode = 13;
        let mut backup = ResetBackup {
            settings: settings_frames(&shown)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect(),
            ..backup_of(&state)
        };
        backup.picture = Some([[1, 2, 3]; 128]);
        backup.layers[Layer::Base1.index()][60] = [0, 0, 0x43, 0]; // as the sim's F10
        // the six raw 0x8C pages of a picture, each read twice after its sentinel
        let pages = |rgb: [u8; 3]| -> Vec<String> {
            rgb.repeat(128).chunks(REPORT_LEN).map(to_hex).collect()
        };
        let (same, other) = (pages([1, 2, 3]), pages([7, 7, 7]));
        // `shows`: the 0x87 before the upload and the one after it
        let run = |board: &[String], shows: &[&'static str]| {
            let mut replies: Vec<&str> = restore_reads();
            for page in board {
                replies.extend(["80010d", page, page]);
            }
            replies.extend(shows);
            let mut dev = sim_loaded(&replies);
            backup
                .save(&dev.reset_root.join(format!("{RESET_DIR}100")))
                .unwrap();
            dev.host.picture = vec![Some([9, 9, 9]); 128];
            dev.set("keys", &Value::LedColor(5, [255, 0, 0])).unwrap();
            dev.backup_dir = None;
            let r = dev.set("factory_restore", &Value::Trigger);
            let saved = dev.backup_dir.take().map(backups);
            let _ = std::fs::remove_dir_all(&dev.reset_root);
            (r, dev, saved)
        };
        let (r, dev, saved) = run(&same, &[PICTURE_1]);
        r.unwrap();
        assert_eq!(saved, None);
        assert_eq!(sim_sets(&dev), [op::SET_LEDPARAM], "the same picture stays");
        assert_eq!(dev.restore_note, "Changes restored: 1");
        // one that differs is read twice, and stays if the two readings differ (#1083)
        let unsure = [&other[..], &pages([0; 3])].concat();
        let (r, dev, saved) = run(&unsure, &[PICTURE_1; 2]);
        r.unwrap();
        assert_eq!((sim_sets(&dev), saved), (vec![op::SET_LEDPARAM], None));
        assert_eq!(dev.restore_note, "Changes restored: 1, refused: 1");
        let other = [&other[..], &other].concat();
        let (r, dev, saved) = run(&other, &[PICTURE_1; 2]);
        r.unwrap();
        let replaced = ("picture-1.bin".to_string(), [7; USERPIC_BYTES].to_vec());
        assert_eq!(saved, Some(vec![replaced]), "what it replaced");
        let mut sets = vec![op::SET_LEDPARAM];
        sets.extend([op::SET_USERPIC; 7]);
        assert_eq!(sim_sets(&dev), sets);
        let mut page = vec![Some([1, 2, 3]); 128];
        page[5] = Some([255, 0, 0]);
        assert_eq!(dev.host.picture, page);
        assert!(dev.host.unsaved() && dev.picture_read);
        assert_eq!(dev.restore_note, "Changes restored: 2");
        // #327: the board went to picture 2 before the upload, then during it
        let mut sets = vec![op::SET_LEDPARAM];
        let (r, dev, _) = run(&other, &[PICTURE_2]);
        r.unwrap();
        assert_eq!(sim_sets(&dev), sets, "not onto picture 2");
        assert_eq!(dev.restore_note, "Changes restored: 1, refused: 1");
        assert!(dev.host.unsaved());
        let (r, dev, _) = run(&other, &[PICTURE_1, PICTURE_2]);
        assert!(r.unwrap_err().to_string().contains("during the upload"));
        sets.extend([op::SET_USERPIC; 7]);
        assert_eq!(sim_sets(&dev), sets);
        assert_eq!(dev.restore_note, "Stopped; changes restored: 1");
        assert!(dev.host.unsaved());
        let (r, dev, _) = run(&[], &[]); // no reply: unread, so nothing uploaded
        assert!(r.is_err());
        assert_eq!(sim_sets(&dev), [op::SET_LEDPARAM]);
        assert_eq!(dev.restore_note, "Stopped; changes restored: 1");
    }

    /// A restore replaces many keys at once, so it saves a layer first, also one that is as our
    /// own last write left it: no other file has the user's newer keys.
    #[test]
    fn a_restore_saves_the_keys_it_replaces() {
        let f10 = |code: &str| format!("{}0000{code}00", "0".repeat(96));
        let (now, back) = (f10("43"), f10("44"));
        let mut replies = restore_reads();
        replies.extend(page_reads(&now));
        replies.extend(page_reads(&back));
        let mut dev = sim_loaded(&replies);
        dev.backup_dir = None;
        let base = Layer::Base1.index();
        dev.stored.left = dev.stored.layers;
        let replaced = dev.stored.layers[base].unwrap();
        let mut backup = backup_of(&captured_state());
        backup.layers[base][60] = [0, 0, 0x44, 0];
        let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
        backup.save(&dir).unwrap();
        dev.set("factory_restore", &Value::Trigger).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT]);
        let saved = backups(dev.backup_dir.take().expect("a backup"));
        let layer = ("keymap_1.bin".to_string(), replaced.as_flattened().to_vec());
        assert_eq!(saved, [layer]);
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    /// A few keys are named; of a longer list the readout says how many, and where the file is.
    #[test]
    fn a_long_not_restored_list_points_at_its_file() {
        let left = vec!["right Shift (Layer 2)".to_string(); 384];
        let dir = std::path::Path::new("/backup/ak820max-reset-100");
        assert_eq!(
            left_readout(&left, dir),
            "384 items, listed in /backup/ak820max-reset-100/not-restored.txt"
        );
        let refused = ["F10 (Layer 1)", "F11 (Layer 1)", "F12 (Layer 2)"]
            .map(|key| format!("{key} (reads back different)"));
        assert_eq!(left_readout(&refused, dir), refused.join(", "));
    }

    /// A second reset before a restore would back up the factory state over the real backup:
    /// refused, nothing read or sent, and the UI says why, until a restore runs to the end.
    #[test]
    fn a_reset_waits_until_the_last_backup_is_restored() {
        let mut dev = sim_loaded(&[]);
        let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
        backup_of(&captured_state()).save(&dir).unwrap();
        let log =
            |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
        let before = log(&dev);
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("hasn't been restored"), "{e}");
        assert!(is_refusal(&e));
        assert!(e.to_string().contains(&format!("{RESET_DIR}100")), "{e}");
        assert_eq!(log(&dev), before, "nothing read or sent");
        let c = reset_controls(true, Some(&dir), "", "");
        let find = |id: &str| c.iter().find(|c| c.id == id).unwrap();
        assert!(!find("factory_reset").enabled && find("factory_restore").enabled);
        assert_eq!(
            find("reset_unrestored").kind,
            Kind::Readout("Restore the last backup first".into())
        );
        assert!(!c.iter().any(|c| c.id == "reset_wait"), "loaded");
        let at = |c: &[Control], id: &str| c.iter().position(|c| c.id == id).unwrap();
        assert!(at(&c, "reset_unrestored") < at(&c, "factory_reset"));
        // right after a reset: unrestored and still loading, so both greyed, both say why
        let fresh = reset_controls(false, Some(&dir), "", "");
        let after = |id: &str| fresh.iter().find(|c| c.id == id);
        assert!(!after("factory_reset").unwrap().enabled);
        assert!(!after("factory_restore").unwrap().enabled);
        for why in ["reset_wait", "reset_unrestored"] {
            assert!(at(&fresh, why) < at(&fresh, "factory_reset"), "{why}");
        }
        let last = format!("{} (not restored)", backup_time(100));
        assert_eq!(find("reset_backup").kind, Kind::Readout(last));
        // restored: the reset goes ahead to its reads (none scripted here)
        std::fs::write(dir.join(RESTORED), b"").unwrap();
        assert!(
            reset_controls(true, Some(&dir), "", "")
                .iter()
                .any(|c| c.id == "factory_reset" && c.enabled)
        );
        let e = dev.set("factory_reset", &Value::Trigger).unwrap_err();
        assert!(!e.to_string().contains("hasn't been restored"), "{e}");
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    /// The preset belongs to the layer the board is on when it's written: 0x85 is read fresh
    /// first, so a board moved to key layer 2 since the plan refuses it; on layer 0 it goes.
    #[test]
    fn a_restored_preset_reads_the_layer_first() {
        let state = captured_state();
        let mut was = state.clone();
        was.hall_preset = (state.hall_preset + 1) % 4;
        let mut backup = ResetBackup {
            settings: settings_frames(&was)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect(),
            ..backup_of(&state)
        };
        backup.layers[Layer::Base1.index()][60] = [0, 0, 0x43, 0]; // as the sim's F10
        let cases = [
            ("8504", vec![], "preset"),
            ("8500", vec![op::SET_HALL_PRESET], ""),
        ];
        for (profile, sets, left) in cases {
            let mut replies = restore_reads();
            replies.push(profile);
            let mut dev = sim_loaded(&replies);
            backup
                .save(&dev.reset_root.join(format!("{RESET_DIR}100")))
                .unwrap();
            dev.set("factory_restore", &Value::Trigger).unwrap();
            assert_eq!(sim_sets(&dev), sets, "{profile}");
            assert_eq!(dev.restore_left, left, "{profile}");
            let _ = std::fs::remove_dir_all(&dev.reset_root);
        }
    }

    /// A clock set back can't file a new backup below the newest, which a restore picks.
    #[test]
    fn a_reset_backup_is_filed_above_the_newest() {
        let mut replies = restore_reads();
        replies.extend(extra_layers([""; 3]).repeat(2));
        let mut dev = sim_loaded(&replies);
        let future = dev.reset_root.join(format!("{RESET_DIR}99999999999"));
        backup_of(&captured_state()).save(&future).unwrap();
        std::fs::write(future.join(RESTORED), b"").unwrap();
        dev.set("factory_reset", &Value::Trigger).unwrap();
        let newest = latest_reset_backup(&dev.reset_root).unwrap();
        assert_eq!(reset_secs(&newest), Some(100_000_000_000));
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    /// A backup of `state` with empty keymaps and macros.
    fn backup_of(state: &State) -> ResetBackup {
        ResetBackup {
            layers: [[[0; 4]; 128]; 6],
            extra: [[[0; 4]; 128]; 3],
            macros: vec![vec![0; MACRO_BYTES]; usize::from(MACRO_SLOTS)],
            settings: settings_frames(state)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect(),
            picture: None,
        }
    }

    /// With the link down and the caches full, a reset or a restore reopens first, which
    /// empties the caches: both refuse as still loading, with nothing sent (#183's review).
    #[test]
    fn a_reopen_before_a_reset_or_restore_refuses_while_loading() {
        let mut dev = sim_reopening(vec![Some(vec![]), Some(vec![]), Some(vec![])]);
        dev.link().unwrap();
        dev.reset_root =
            std::env::temp_dir().join(format!("rgbgui-test-reopen-{}", std::process::id()));
        let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
        backup_of(&captured_state()).save(&dir).unwrap();
        std::fs::write(dir.join(RESTORED), b"").unwrap(); // so a reset may go ahead
        for id in ["factory_reset", "factory_restore"] {
            load_everything(&mut dev);
            dev.drop_link(); // as a raw OS error does
            let e = dev.set(id, &Value::Trigger).unwrap_err();
            assert!(e.to_string().contains("still loading"), "{id}: {e}");
            assert!(is_refusal(&e), "{id}");
            assert!(sim_sets(&dev).is_empty(), "{id}");
        }
        let _ = std::fs::remove_dir_all(&dev.reset_root);
    }

    #[test]
    fn a_reset_backup_reads_back_and_refuses_damage() {
        let state = captured_state();
        let mut layers = [[[0; 4]; 128]; 6];
        layers[Layer::Base1.index()][60] = [0, 0, 0x43, 0];
        let backup = ResetBackup {
            layers,
            extra: [[[0; 4]; 128]; 3],
            macros: vec![vec![0; MACRO_BYTES]; usize::from(MACRO_SLOTS)],
            settings: settings_frames(&state)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect(),
            picture: Some([[1, 2, 3]; 128]),
        };
        let root = std::env::temp_dir().join(format!("rgbgui-test-rbl-{}", std::process::id()));
        let (old, new) = (
            root.join(format!("{RESET_DIR}100")),
            root.join(format!("{RESET_DIR}200")),
        );
        backup.save(&old).unwrap();
        backup.save(&new).unwrap();
        assert_eq!(latest_reset_backup(&root), Some(new.clone()));
        assert_eq!(ResetBackup::load(&new).unwrap(), backup);
        // a folder in the way: the save fails and leaves no partial folder behind
        assert!(backup.save(&new).is_err());
        let left: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
        assert_eq!(left.len(), 2, "{left:?}");
        // each damaged or missing part is named, one at a time, from a whole backup
        let settings = std::fs::read_to_string(new.join("settings.txt")).unwrap();
        let cut = settings.lines().take(6).collect::<Vec<_>>().join("\n") + "\n";
        let damage: [(&str, &dyn Fn()); 7] = [
            ("layer6.bin", &|| {
                std::fs::write(new.join("layer6.bin"), [0; 10]).unwrap()
            }),
            ("macro-50.bin", &|| {
                std::fs::remove_file(new.join("macro-50.bin")).unwrap()
            }),
            ("settings.txt", &|| {
                std::fs::write(new.join("settings.txt"), "").unwrap()
            }),
            ("settings.txt", &|| {
                std::fs::write(new.join("settings.txt"), &cut).unwrap()
            }),
            ("settings.txt", &|| {
                let extra = settings.clone() + "debounce 1100\n";
                std::fs::write(new.join("settings.txt"), extra).unwrap()
            }),
            ("picture.bin", &|| {
                std::fs::remove_file(new.join("picture.bin")).unwrap()
            }),
            ("settings.txt", &|| {
                // debounce's opcode flipped to a keymap write (0x13)
                let flipped = settings.replace("debounce 11", "debounce 13");
                std::fs::write(new.join("settings.txt"), flipped).unwrap()
            }),
        ];
        for (part, harm) in damage {
            let _ = std::fs::remove_dir_all(&new);
            backup.save(&new).unwrap();
            harm();
            let e = ResetBackup::load(&new).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{part}");
            assert!(e.to_string().contains(part), "{part}: {e}");
        }
        // without a picture, its line says so and no picture.bin is needed
        let none = ResetBackup {
            picture: None,
            ..backup.clone()
        };
        let _ = std::fs::remove_dir_all(&new);
        none.save(&new).unwrap();
        assert!(!new.join("picture.bin").exists());
        assert_eq!(ResetBackup::load(&new).unwrap(), none);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_restore_writes_only_what_differs_the_layer_before_the_preset() {
        let state = captured_state();
        let mut was = state.clone();
        was.debounce = state.debounce + 1;
        was.profile = 4;
        let mut layers = [[[0; 4]; 128]; 6];
        layers[Layer::Base1.index()][60] = [0, 0, 0x44, 0]; // F10 was F11
        layers[Layer::Tap1.index()][60] = [0, 0, 0x43, 0]; // a mod-tap row
        let blob = encode_macro_steps(
            1,
            &[Step::Key {
                usage: 0x0007_0004,
                down: true,
            }],
        )
        .unwrap();
        let mut macros = vec![vec![0; MACRO_BYTES]; usize::from(MACRO_SLOTS)];
        macros[0][..blob.len()].copy_from_slice(&blob);
        let backup = ResetBackup {
            layers,
            extra: [[[0; 4]; 128]; 3],
            macros,
            settings: settings_frames(&was)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect(),
            picture: None,
        };
        let mut stored = Stored::new();
        for layer in Layer::ALL {
            stored.layers[layer.index()] = Some([[0; 4]; 128]);
        }
        stored.macros = vec![Some(vec![0; MACRO_BYTES]); usize::from(MACRO_SLOTS)];
        let (writes, skipped) = plan_restore(&backup, &state, &stored);
        let kinds: Vec<String> = writes
            .iter()
            .map(|w| match w {
                RestoreWrite::Frame(n, _) => n.clone(),
                RestoreWrite::Slot(l, s, _) => format!("{} {s}", l.id()),
                RestoreWrite::Macro(s, ..) => format!("macro {s}"),
                RestoreWrite::Picture(n, _) => format!("picture {n}"),
            })
            .collect();
        assert_eq!(kinds, ["debounce", "layer", "keymap_1 60", "macro 0"]);
        // a backup taken on key layer 2 holds layer 2's preset, which is never written
        assert_eq!(
            skipped,
            [
                "switch preset (was Comfort; it can only be set with Layer 1 active)",
                "the extra actions of mod-tap and DKS keys"
            ]
        );
        let names = |writes: &[RestoreWrite]| -> Vec<String> {
            let frame = |w: &RestoreWrite| match w {
                RestoreWrite::Frame(n, _) => Some(n.clone()),
                _ => None,
            };
            writes.iter().filter_map(frame).collect()
        };
        let frames = |st: &State| -> Vec<(String, Report)> {
            settings_frames(st)
                .into_iter()
                .map(|(n, f)| (n.to_string(), f.unwrap()))
                .collect()
        };
        // on layer 0 in the backup, the board now on layer 2: the layer, then the preset,
        // though the preset read on layer 2 looks the same
        let mut on2 = state.clone();
        on2.profile = 4;
        let layer0 = ResetBackup {
            settings: frames(&state),
            ..backup_of(&state)
        };
        assert_eq!(
            names(&plan_restore(&layer0, &on2, &stored).0),
            ["layer", "preset"]
        );
        // both on layer 0: a changed preset goes alone
        let mut comfort = state.clone();
        comfort.hall_preset = (state.hall_preset + 1) % 4;
        assert_eq!(
            names(&plan_restore(&layer0, &comfort, &stored).0),
            ["preset"]
        );
        // nothing differs: nothing to write
        let mut same = backup.clone();
        same.settings = settings_frames(&state)
            .into_iter()
            .map(|(n, f)| (n.to_string(), f.unwrap()))
            .collect();
        same.layers = [[[0; 4]; 128]; 6];
        same.macros = vec![vec![0; MACRO_BYTES]; usize::from(MACRO_SLOTS)];
        assert_eq!(plan_restore(&same, &state, &stored), (vec![], vec![]));
        // the picture goes with the number its lighting frame selects
        let mut second = state.clone();
        (second.led.mode, second.led.flags) = (13, 0x10);
        same.settings = frames(&second);
        same.picture = Some([[1, 2, 3]; 128]);
        let writes = plan_restore(&same, &state, &stored).0;
        assert_eq!(names(&writes), ["lighting"]);
        let picture = RestoreWrite::Picture(1, Box::new([[1, 2, 3]; 128]));
        assert_eq!(writes[1..], [picture]);
    }

    /// Macros are planned as write_macro sends them, at least once: an empty slot with
    /// repeat 0 equals one read back as 1, and repeat 0 with steps is written as 1. A blob this
    /// driver can't read is listed, even when the board's can't be read either.
    #[test]
    fn a_restore_plans_macros_as_write_macro_sends_them() {
        let press = [Step::Key {
            usage: 0x0007_0004,
            down: true,
        }];
        let mut backup = backup_of(&captured_state());
        let mut twice = encode_macro_steps(1, &press).unwrap();
        twice[0] = 0; // repeat 0
        backup.macros[2][..twice.len()].copy_from_slice(&twice);
        backup.macros[3][..4].copy_from_slice(&hex("0100ee80")[..4]);
        let mut stored = Stored::new();
        for layer in Layer::ALL {
            stored.layers[layer.index()] = Some([[0; 4]; 128]);
        }
        stored.macros = vec![Some(vec![0; MACRO_BYTES]); usize::from(MACRO_SLOTS)];
        stored.macros[1].as_mut().unwrap()[0] = 1; // empty, read back as repeat 1
        let mut board = vec![0xFF; MACRO_BYTES];
        board[..4].copy_from_slice(&hex("0100ee81")[..4]);
        stored.macros[3] = Some(board); // unreadable on the board too
        let (writes, skipped) = plan_restore(&backup, &captured_state(), &stored);
        assert_eq!(writes, [RestoreWrite::Macro(2, 1, press.to_vec())]);
        assert_eq!(skipped, ["macro 4"]);
    }

    #[test]
    fn the_reset_controls_wait_for_a_load_and_a_backup() {
        let c = reset_controls(false, None, "", "");
        let enabled = |c: &[Control], id: &str| c.iter().find(|c| c.id == id).unwrap().enabled;
        assert!(!enabled(&c, "factory_reset") && !enabled(&c, "factory_restore"));
        assert!(
            c.iter().any(|c| c.id == "reset_wait"),
            "says why it's greyed"
        );
        // the reset never ships without its confirmation, and it names what goes for good
        let reset = c.iter().find(|c| c.id == "factory_reset").unwrap();
        let text = reset.confirm.as_deref().expect("a confirmation");
        assert!(
            text.contains("pairings") && text.contains("can't be undone"),
            "{text}"
        );
        // closing waits for the running command, so it doesn't call the reset off
        assert!(
            text.contains("closing RGB GUI doesn't stop the reset"),
            "{text}"
        );
        // the restore asks too, at any time: it replaces what was changed since the backup
        let restore = c.iter().find(|c| c.id == "factory_restore").unwrap();
        let text = restore.confirm.as_deref().expect("a confirmation");
        assert!(text.contains("replace what is on the keyboard"), "{text}");
        let root = std::env::temp_dir().join(format!("rgbgui-test-rc-{}", std::process::id()));
        let dir = root.join(format!("{RESET_DIR}1797960000"));
        std::fs::create_dir_all(&dir).unwrap();
        let made = backup_time(1_797_960_000); // 2026-12-22 17:20 UTC
        assert!(made.starts_with("2026-12-2") && made.len() == 16, "{made}");
        // unrestored, then restored: every readout but the wrapping lists fits its 52 characters
        let left = left_readout(&vec!["macro 4".to_string(); 20], &dir);
        let unrestored = reset_controls(true, Some(&dir), "Changes restored: 3", &left);
        std::fs::write(dir.join(RESTORED), b"").unwrap();
        let c = reset_controls(true, Some(&dir), "Changes restored: 3", &left);
        assert!(enabled(&c, "factory_reset") && enabled(&c, "factory_restore"));
        assert!(!c.iter().any(|c| c.id == "reset_wait"));
        for c in c.iter().chain(&unrestored) {
            if let Kind::Readout(t) = &c.kind {
                let wraps = ["reset_lost", "restore_left"].contains(&&*c.id);
                assert!(wraps || t.len() <= 52, "{}: {t}", c.id);
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn leaving_mod_tap_empties_the_tap_slot_first() {
        let tapped = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&tapped)); // layer 0
        replies.extend(page_reads(&tapped)); // layer 1 holds a tap at F10
        replies.extend(page_reads(""));
        replies.extend(page_reads(""));
        replies.extend(page_reads(&tapped)); // pre-read
        replies.extend(page_reads("")); // read-back: emptied
        let mut dev = sim_with_layers(&replies);
        let mut taps = [[0u8; 4]; 128];
        taps[60] = [0, 0, 0x43, 0];
        dev.stored.layers[Layer::Tap1.index()] = Some(taps);
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        dev.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT, op::SET_HALL_KEY]);
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let clear = frames.iter().find(|f| f[0] == op::SET_KEY_SLOT).unwrap();
        assert_eq!(&clear[..12], &hex("13013c00000000af00000000")[..12]);
        let mut want = F10_LAYERS_0_TO_3.to_vec();
        want.extend([(1, 3); 4]);
        assert_eq!(page_requests(&dev), want);
        let _ = std::fs::remove_dir_all(dev.backup_dir.clone().unwrap());
    }

    #[test]
    fn esc_and_fn_never_take_an_advanced_mode() {
        let replies: Vec<&str> = ["8500", "9d03"].repeat(6);
        let mut dev = sim(&replies);
        for slot in [0, 65] {
            for mode in [2.0, 3.0, 4.0] {
                let e = dev
                    .set("hall_mode", &Value::KeyValue(slot, mode))
                    .unwrap_err();
                assert_eq!(
                    e.kind(),
                    io::ErrorKind::Unsupported,
                    "slot {slot} mode {mode}"
                );
            }
        }
        assert!(sim_sets(&dev).is_empty());
        let record = |slot, mode| {
            let mut r = encode_hall_key(
                0,
                60,
                &HallKey {
                    mode,
                    ..HALL_DEFAULT
                },
            )
            .unwrap();
            r[6] = slot;
            r
        };
        for mode in [0x02, 0x03, 0x04, 0x05] {
            assert!(
                !payload_ok(&record(0, mode)) && !payload_ok(&record(65, mode)),
                "{mode:#04x}"
            );
        }
        assert!(
            payload_ok(&record(65, 0x00)) && payload_ok(&record(65, 0x80)),
            "Normal and RT stay"
        );
    }

    #[test]
    fn a_refused_mode_change_keeps_the_keys_known_values() {
        let f10 = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10)); // layer 0: F10 types F10, so the tap needs a write
        for _ in 1..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = sim_with_layers(&replies);
        dev.stored.layers[Layer::Tap1.index()] = None; // not loaded yet
        let custom = HallKey {
            actuation: 5,
            ..HALL_DEFAULT
        };
        dev.host.hall[60] = Some(custom);
        let e = dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap_err();
        assert!(e.to_string().contains("still loading"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        assert_eq!(
            dev.host.hall[60],
            Some(custom),
            "nothing sent (a SET forgets them first), nothing forgotten"
        );
        // the cached tap layer disagrees with the fresh read: refused and reloaded, nothing sent
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10));
        for _ in 1..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = sim_with_layers(&replies);
        let mut stale = [[0u8; 4]; 128];
        stale[60] = [0, 0, 0x2C, 0];
        dev.stored.layers[Layer::Tap1.index()] = Some(stale);
        let e = dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap_err();
        assert!(e.to_string().contains("reloading"), "{e}");
        assert!(sim_sets(&dev).is_empty() && dev.stored.layers[Layer::Tap1.index()].is_none());
    }

    #[test]
    fn a_key_remapped_to_fn_never_toggles_in_either_order() {
        let fn_page = format!("{}0a010000", "0".repeat(96)); // F10 remapped to Fn
        // mode after remap: the fresh layer-0 read shows Fn, so toggle, mod-tap and DKS are refused
        for mode in [2.0, 3.0, 4.0, 5.0] {
            let mut replies = vec!["8500", "9d03"];
            replies.extend(page_reads(&fn_page));
            for _ in 1..=3 {
                replies.extend(page_reads(""));
            }
            let mut dev = sim_with_layers(&replies);
            let e = dev
                .set("hall_mode", &Value::KeyValue(60, mode))
                .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported, "mode {mode}");
            assert!(sim_sets(&dev).is_empty());
        }
        // a mod-tap keeps a tap already in layer 1: refused if another tool left Fn there
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(""));
        replies.extend(page_reads(&fn_page)); // layer 1 holds Fn at F10
        replies.extend(page_reads(""));
        replies.extend(page_reads(""));
        let mut dev = sim_with_layers(&replies);
        let e = dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported, "kept Fn tap");
        assert!(sim_sets(&dev).is_empty());
        // remap after mode: a key toggled this session can't become Fn or Right Fn
        let mut dev = sim_with_layers(&[]);
        dev.host.hall[60] = Some(HallKey {
            mode: 0x04,
            ..HALL_DEFAULT
        });
        let k = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        let fn_named = dev.actions.decode([0x0A, 0x01, 0, 0], Layer::Base1, 60);
        let e = dev
            .set("keymap_1", &Value::Action(k, fn_named))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert!(
            dev.link
                .as_ref()
                .unwrap()
                .0
                .transport
                .frames
                .iter()
                .all(|f| f[0] != op::SET_KEY_SLOT)
        );
        dev.host.hall[60] = Some(HallKey {
            mode: DKS,
            ..HALL_DEFAULT
        });
        let fn_named = dev.actions.decode([0x0A, 0x01, 0, 0], Layer::Base1, 60);
        let e = dev
            .set("keymap_1", &Value::Action(k, fn_named))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported, "DKS action 1");
        // DKS keeps its action rows: an Fn another tool left in layer 2 is refused, nothing sent
        let mut replies = vec![];
        replies.extend(page_reads(""));
        replies.extend(page_reads(""));
        replies.extend(page_reads(&fn_page)); // layer 2 holds Fn at F10
        replies.extend(page_reads(""));
        let mut dev = sim_with_layers(&replies);
        let e = dev.plan_bindings(60, DKS).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported, "kept Fn in a DKS row");
        assert!(sim_sets(&dev).is_empty());
        // and Fn is never a tap action or DKS action 2..4, whatever the mode
        for layer in 1..=3 {
            assert!(
                encode_binding(layer, 60, [0x0A, 0x01, 0, 0]).is_none(),
                "layer {layer}"
            );
        }
        assert!(encode_binding(1, 60, [0x0A, 0x01, 0, 0]).is_none());
        assert!(
            encode_binding(1, 60, [0x0A, 0x01, 0x01, 0]).is_none(),
            "Right Fn"
        );
    }

    #[test]
    fn refusals_inside_the_binding_write_keep_the_keys_values() {
        let f10 = format!("{}00004300", "0".repeat(96));
        let custom = HallKey {
            actuation: 5,
            ..HALL_DEFAULT
        };
        // the backup can't be written (its folder is a file): refused before any SET
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10));
        for _ in 1..=3 {
            replies.extend(page_reads(""));
        }
        let mut dev = sim_with_layers(&replies);
        let blocker =
            std::env::temp_dir().join(format!("rgbgui-test-blocker-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        dev.backup_dir = Some(blocker.join("inside-a-file"));
        dev.host.hall[60] = Some(custom);
        assert!(dev.set("hall_mode", &Value::KeyValue(60, 4.0)).is_err());
        assert!(sim_sets(&dev).is_empty());
        assert_eq!(dev.host.hall[60], Some(custom), "backup failure");
        let _ = std::fs::remove_file(&blocker);
        // the pre-read shows another entry changed on that page: refused before the SET
        let changed = format!("{}0000040000000000", "0".repeat(88)); // slot 59 now holds A
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10));
        for _ in 1..=3 {
            replies.extend(page_reads(""));
        }
        replies.extend(page_reads(&changed)); // write_key_slot's pre-read of layer 1
        let mut dev = sim_with_layers(&replies);
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        dev.host.hall[60] = Some(custom);
        let e = dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap_err();
        assert!(e.to_string().contains("changed on the keyboard"), "{e}");
        assert!(sim_sets(&dev).is_empty() && is_refusal(&e));
        assert_eq!(dev.host.hall[60], Some(custom), "pre-read mismatch");
        let _ = std::fs::remove_dir_all(dev.backup_dir.clone().unwrap());
    }

    /// #511: the same mismatch at the key's second binding, after the first was written.
    #[test]
    fn a_key_mode_stopped_halfway_is_no_refusal() {
        let f10 = format!("{}00004300", "0".repeat(96));
        let changed = format!("{}0000040000004300", "0".repeat(88));
        let mut replies = vec!["8500", "9d03"];
        for page in [&*f10, &f10, &f10, ""] {
            replies.extend(page_reads(page)); // layers 0..3: F10 in the first three
        }
        replies.extend(page_reads(&f10)); // layer 1's pre-read
        replies.extend(page_reads("")); // and read-back: emptied
        replies.extend(page_reads(&changed)); // layer 2's pre-read
        let mut dev = sim_with_layers(&replies);
        let mut keys = [[0u8; 4]; 128];
        keys[60] = [0, 0, 0x43, 0];
        for layer in [Layer::Tap1, Layer::Dks3] {
            dev.stored.layers[layer.index()] = Some(keys);
        }
        std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
        let e = dev.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap_err();
        assert!(e.to_string().contains("changed on the keyboard"), "{e}");
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT]);
        assert!(!is_refusal(&e));
        let _ = std::fs::remove_dir_all(dev.backup_dir.clone().unwrap());
    }

    #[test]
    fn dks_records_carry_the_start_point_and_trigger_maps() {
        // the grid's cells pack row by row, stage s at bits 2s..2s+2
        let mut cells = vec![0u8; 16];
        cells[..4].copy_from_slice(&[1, 1, 0, 0]); // action 1: tap past start and at the bottom
        cells[12..].copy_from_slice(&[3, 3, 2, 0]); // action 4: the vendor's widest bar
        let maps = dks_maps(&cells).unwrap();
        assert_eq!(maps, [0x05, 0, 0, 0x2F]);
        assert_eq!(dks_cells(maps), cells);
        assert!(dks_maps(&cells[1..]).is_none() && dks_maps(&[4; 16]).is_none());
        // a hold can't start at the last stage: nothing would release it
        for last in [2, 3] {
            let mut held = cells.clone();
            held[7] = last; // action 2, release past start
            assert!(dks_maps(&held).is_none(), "last stage {last}");
        }
        // a Keep holding (3) needs a hold after it; a Hold to next (2) ends on its own
        for (row, ok) in [
            ([3, 0, 0, 0], false),
            ([3, 1, 0, 0], false),
            ([0, 0, 3, 0], false),
            ([3, 2, 0, 0], true),
            ([0, 3, 3, 2], false),
            ([0, 3, 2, 0], true),
            ([2, 0, 0, 0], true),
        ] {
            let mut grid = cells.clone();
            grid[4..8].copy_from_slice(&row);
            assert_eq!(dks_maps(&grid).is_some(), ok, "{row:?}");
        }
        let key = HallKey {
            mode: DKS,
            dks_maps: [0x05, 0, 0, 0],
            ..HALL_DEFAULT
        };
        let r = encode_hall_key(0, 60, &key).unwrap();
        assert_eq!(
            &r[..26],
            &hex("1a00010212003c941c0202050500000014000000000000000024")[..26]
        );
        // the start point 3..=23 (0.5..2.5 mm); outside DKS, bytes 11..15 stay zero
        for (start, ok) in [(2, false), (3, true), (23, true), (24, false)] {
            let mut bad = r;
            bad[11] = start;
            assert_eq!(payload_ok(&bad), ok, "start {start}");
        }
        let normal = encode_hall_key(
            0,
            60,
            &HallKey {
                dks_maps: [5, 0, 0, 0],
                ..HALL_DEFAULT
            },
        )
        .unwrap();
        assert!(
            normal[11..16].iter().all(|b| *b == 0),
            "DKS fields only in DKS mode"
        );
        let mut stray = normal;
        stray[12] = 5;
        assert!(!payload_ok(&stray));
        for map in [0x80, 0xC0] {
            let mut held = r;
            held[13] = map;
            assert!(!payload_ok(&held), "{map:#04x}: a hold from the last stage");
        }
        let mut lone = r;
        lone[13] = 0x30; // action 2: Keep holding at release from bottom, then nothing
        assert!(!payload_ok(&lone));
        assert_eq!(
            hall_change(HALL_DEFAULT, "hall_dks_start", 1.2).map(|k| k.dks_start),
            Some(10)
        );
    }

    #[test]
    fn entering_dks_seeds_a_grid_that_types_only_when_the_known_grid_is_empty() {
        let enter = |key: HallKey| hall_change(key, "hall_mode", 5.0).unwrap();
        // from an empty grid: action 1 held from press past start to release past start
        let seeded = enter(HALL_DEFAULT);
        assert_eq!(seeded.dks_maps, [0x2F, 0, 0, 0]);
        assert_eq!(dks_cells(seeded.dks_maps)[..4], [3, 3, 2, 0]);
        let r = encode_hall_key(0, 60, &seeded).unwrap();
        assert_eq!(
            &r[..26],
            &hex("1a00010212003c941c0202052f00000014000000000000000024")[..26]
        );
        assert!(
            payload_ok(&r) && DKS_SEED.iter().all(|m| m >> 6 <= 1),
            "last stage 0"
        );
        // never over a grid set this session, in DKS or left from it
        let set = HallKey {
            mode: 0x00,
            dks_maps: [0x05, 0, 0, 0],
            ..HALL_DEFAULT
        };
        assert_eq!(enter(set).dks_maps, [0x05, 0, 0, 0]);
        let other_row = HallKey {
            dks_maps: [0, 0, 0x01, 0],
            ..HALL_DEFAULT
        };
        assert_eq!(enter(other_row).dks_maps, [0, 0, 0x01, 0]);
        // other modes keep their maps (and send none)
        assert_eq!(
            hall_change(HALL_DEFAULT, "hall_mode", 4.0)
                .unwrap()
                .dks_maps,
            [0; 4]
        );
    }

    #[test]
    fn dks_is_offered_with_its_controls_and_paths() {
        // offered: a Key mode option, the start point and grid right after the mod-tap time,
        // and the action-row keymaps for layers 2 and 3
        assert_eq!(
            hall_change(HALL_DEFAULT, "hall_mode", 5.0).map(|k| k.mode),
            Some(DKS)
        );
        let custom = State {
            hall_preset: CUSTOM_PRESET,
            ..captured_state()
        };
        let c = controls_for("1.13", &custom, &Host::default());
        let at = c.iter().position(|c| c.id == "hall_mt_time").unwrap();
        assert_eq!(
            (c[at + 1].id.as_str(), c[at + 2].id.as_str()),
            ("hall_dks_start", "hall_dks")
        );
        assert!(c[at + 1].enabled && c[at + 2].enabled, "enabled in Custom");
        let maps = keymap_controls(&Stored::new(), &mut Actions::default());
        let ids: Vec<_> = maps.iter().map(|c| c.id.as_str()).collect();
        assert!(ids.contains(&"keymap_1_dks3") && ids.contains(&"keymap_1_dks4"));
        let tap = maps.iter().find(|c| c.id == "keymap_1_tap").unwrap();
        assert_eq!(tap.label, "Layer 1 taps (mod-tap), DKS action 2");
        // DKS on F10 with empty action rows: no binding writes, just the record; then the grid
        let mut replies = vec!["8500", "9d03"];
        for _ in 0..=3 {
            replies.extend(page_reads(""));
        }
        replies.extend(["8500", "9d03"]); // the grid write's fresh reads
        let mut dev = sim_with_layers(&replies);
        dev.set("hall_mode", &Value::KeyValue(60, 5.0)).unwrap();
        let record = *dev
            .link
            .as_ref()
            .unwrap()
            .0
            .transport
            .frames
            .last()
            .unwrap();
        assert_eq!(
            (record[3], record[11], record[12..16].to_vec()),
            (DKS, 5, DKS_SEED.to_vec())
        );
        let shown = dks_controls(&dev.host);
        let Kind::KeyGrid { values, .. } = &shown[1].kind else {
            panic!()
        };
        let seeded = values[KEYS.iter().position(|k| k.led_index == 60).unwrap()].clone();
        assert_eq!(
            seeded.as_deref().map(|c| &c[..4]),
            Some(&[3, 3, 2, 0][..]),
            "set, not unknown"
        );
        let i = KEYS.iter().position(|k| k.led_index == 60).unwrap();
        let mut cells = vec![0u8; 16];
        cells[..2].copy_from_slice(&[1, 1]);
        dev.set("hall_dks", &Value::KeyGrid(i, cells.clone()))
            .unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY, op::SET_HALL_KEY]);
        // a lone Keep holding: refused before anything is read or sent
        let mut lone = vec![0u8; 16];
        lone[1] = 3; // action 1: Keep holding at Bottom out, then nothing
        let frames = dev.link.as_ref().unwrap().0.transport.frames.len();
        let e = dev.set("hall_dks", &Value::KeyGrid(i, lone)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(e.to_string(), HOLD_MUST_END);
        assert_eq!(dev.link.as_ref().unwrap().0.transport.frames.len(), frames);
        let last = *dev
            .link
            .as_ref()
            .unwrap()
            .0
            .transport
            .frames
            .last()
            .unwrap();
        assert_eq!((last[3], last[11], last[12]), (DKS, 5, 0x05));
        // its controls show the cells for that key only, and the start point for DKS keys only
        let dks = dks_controls(&dev.host);
        let Kind::KeyGrid {
            values,
            rows,
            cols,
            options,
            ..
        } = &dks[1].kind
        else {
            panic!()
        };
        assert_eq!((rows.len(), cols.len(), options.len()), (4, 4, 4));
        let Kind::KeyGrid { allowed, .. } = &dks[1].kind else {
            panic!()
        };
        assert_eq!(
            allowed,
            &vec![vec![], vec![], vec![0, 1, 2], vec![0, 1]],
            "as dks_maps refuses"
        );
        assert_eq!(values[i].as_deref(), Some(&cells[..]));
        assert!(
            values
                .iter()
                .enumerate()
                .all(|(j, v)| j == i || v.is_none()),
            "unknown elsewhere"
        );
        let Kind::PerKeyValue { values, .. } = &dks[0].kind else {
            panic!()
        };
        assert!(
            (values[60] - 0.7).abs() < 1e-6 && values.iter().filter(|v| !v.is_nan()).count() == 1
        );
        // the grid and the start point need DKS; the grid needs Custom and layer 1
        for (replies, why) in [
            (vec!["8500", "9d00"], "Comfort"),
            (vec!["8504", "9d03"], "layer 2"),
        ] {
            let mut dev = sim_with_layers(&replies);
            dev.host.hall[60] = Some(HallKey {
                mode: DKS,
                ..HALL_DEFAULT
            });
            let e = dev
                .set("hall_dks", &Value::KeyGrid(i, cells.clone()))
                .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{why}");
            assert!(sim_sets(&dev).is_empty(), "{why}");
        }
        let early =
            sim_with_layers(&["8500", "9d03"]).set("hall_dks", &Value::KeyGrid(i, cells.clone()));
        assert_eq!(
            early.unwrap_err().kind(),
            io::ErrorKind::Unsupported,
            "not in DKS"
        );
        let start =
            sim_with_layers(&["8500", "9d03"]).set("hall_dks_start", &Value::KeyValue(60, 1.0));
        let e = start.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert_eq!(
            e.to_string(),
            "The \"F10\" key isn't in DKS mode: set its Key mode to DKS first"
        );
        // an action in layer 2 or 3 needs DKS
        let mut dev = sim_with_layers(&[]);
        let k = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        let e = dev
            .set(
                "keymap_1_dks3",
                &Value::Action(k, Action::Keys(vec![0x0007_002C])),
            )
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert_eq!(
            e.to_string(),
            "The \"F10\" key needs the DKS key mode for this action (set with this app)"
        );
    }

    /// Detection in picture mode doesn't read the stored picture either; a plain refresh does.
    #[test]
    fn detection_skips_the_stored_picture_read() {
        let mut replies = PASS.to_vec();
        replies[0] = "870d020400000000"; // picture mode, picture 1
        let mut dev = sim(&replies);
        dev.controls().unwrap();
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        assert!(
            frames.iter().all(|f| f[0] != op::GET_USERPIC),
            "read the picture"
        );
        assert!(!dev.picture_read, "left for the next read");
        // #787: that is the one after the first idle slice, not the refresh 30 s later. Once: the
        // reads after the slices that follow take nothing from the board
        let half = Duration::from_millis(500);
        let feed = |dev: &mut Ak820Max<Fake, FakeClock>, replies: Vec<Report>| {
            dev.link.as_mut().unwrap().0.transport.replies = replies;
        };
        let layer: Vec<Report> = layer_replies(1).iter().map(|r| hex(r)).collect();
        feed(&mut dev, layer.clone());
        assert!(dev.background(half, &|| false).unwrap());
        let mut read: Vec<Report> = replies.iter().map(|r| hex(r)).collect();
        read.extend(stored_picture([1, 2, 3]));
        read.push(hex(replies[0]));
        feed(&mut dev, read);
        dev.controls().unwrap();
        assert_eq!(dev.host.picture[5], Some([1, 2, 3]));
        feed(&mut dev, layer);
        assert!(dev.background(half, &|| false).unwrap());
        let log =
            |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
        let before = log(&dev);
        dev.controls().unwrap();
        assert_eq!(log(&dev), before);
        assert_eq!(dev.stored.loaded(), (2, 0), "and the keymaps go on");
    }

    /// #837: a failed read of the picture is repeated by the next refresh, but not by each step of
    /// loading the keymaps.
    #[test]
    fn a_picture_that_failed_to_read_is_read_again() {
        let mut replies = PASS.to_vec();
        replies[0] = "870d020400000000"; // picture mode, picture 1
        let mut dev = sim(&replies);
        let half = Duration::from_millis(500);
        let feed = |dev: &mut Ak820Max<Fake, FakeClock>, replies: Vec<Report>| {
            dev.link.as_mut().unwrap().0.transport.replies = replies;
        };
        let asked = |dev: &Ak820Max<Fake, FakeClock>| {
            let frames = &dev.link.as_ref().unwrap().0.transport.frames;
            frames.iter().filter(|f| f[0] == op::GET_USERPIC).count()
        };
        let state: Vec<Report> = replies.iter().map(|r| hex(r)).collect();
        let layer: Vec<Report> = layer_replies(1).iter().map(|r| hex(r)).collect();
        dev.controls().unwrap();
        feed(&mut dev, layer.clone());
        dev.background(half, &|| false).unwrap();
        // the picture's first page reads different the second time, at each try
        let mut fails = state.clone();
        fails.extend([hex(IDENTIFY[1]), [1; 64], [2; 64]]);
        feed(&mut dev, fails.clone());
        dev.controls().unwrap();
        assert_eq!((asked(&dev), dev.host.picture[5]), (2, None));
        feed(&mut dev, layer);
        dev.background(half, &|| false).unwrap();
        dev.controls().unwrap();
        assert_eq!(asked(&dev), 2, "a loading step");
        let red = Value::LedColor(5, [255, 0, 0]);
        dev.set("keys", &red).unwrap();
        dev.controls().unwrap();
        assert_eq!(asked(&dev), 2, "a painted key");
        dev.host.edits.clear();
        dev.host.picture[5] = None;
        for refresh in 2..5 {
            feed(&mut dev, fails.clone());
            dev.controls().unwrap();
            assert_eq!(asked(&dev), 2 * refresh, "one try each");
        }
        // this one works, and none after it asks again
        let mut read = state;
        read.extend(stored_picture([1, 2, 3]));
        read.push(hex(replies[0]));
        feed(&mut dev, read);
        dev.controls().unwrap();
        assert_eq!(dev.host.picture[5], Some([1, 2, 3]));
        let all = asked(&dev);
        feed(&mut dev, fails);
        dev.controls().unwrap();
        assert_eq!(asked(&dev), all);
    }

    /// A sim whose link can reopen: each open takes the next reply list (IDENTIFY first); a
    /// `None` entry makes that open fail.
    fn sim_reopening(links: Vec<Option<Vec<&'static str>>>) -> Ak820Max<Fake, FakeClock> {
        let now = Now::default();
        let mut fakes: Vec<Option<Fake>> = links
            .into_iter()
            .map(|l| {
                l.map(|replies| {
                    let mut all: Vec<&str> = IDENTIFY.to_vec();
                    all.extend_from_slice(&replies);
                    Fake {
                        replies: all.iter().map(|r| hex(r)).collect(),
                        log: vec![],
                        frames: vec![],
                        board_led: None,
                        now: now.clone(),
                    }
                })
            })
            .collect();
        fakes.reverse();
        let open = Box::new(move || match fakes.pop() {
            Some(Some(f)) => Ok(f),
            Some(None) => Err(io::Error::other("open failed once")),
            None => Err(io::Error::other("no more opens")),
        });
        let mut dev = Ak820Max::new("sim".into(), open, FakeClock(now));
        dev.state = Some(captured_state());
        dev.reset_root = scratch_root();
        dev.detected = true;
        static SIMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SIMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        dev.modes_key = format!("reopening-{n}");
        dev.marks = load_marks(&dev.modes_key);
        dev.values = load_values(&dev.modes_key, 0);
        dev
    }

    /// Replies for `layers` whole keymap layers: one sentinel, then each page twice.
    fn layer_replies(layers: usize) -> Vec<&'static str> {
        let mut r = Vec::new();
        for _ in 0..layers {
            r.push("80010d");
            r.extend(["", ""].repeat(usize::from(KEYMAP_PAGES)));
        }
        r
    }

    /// #255: a refresh never loads; idle time loads at least one layer or macro a call and
    /// starts none once the budget is used (a layer is 17 reads, ~1.7 s); the `controls()`
    /// right after a slice reads nothing, and the next one reads the board.
    #[test]
    fn background_loads_a_unit_at_a_time_and_controls_stay_cheap() {
        let mut replies = PASS.to_vec(); // detection
        replies.extend(layer_replies(2));
        replies.extend(PASS); // the next refresh
        let mut dev = sim(&replies);
        dev.controls().unwrap();
        assert_eq!(dev.stored.loaded(), (0, 0), "a refresh never loads");
        let half = Duration::from_millis(500);
        assert!(dev.background(half, &|| false).unwrap());
        assert_eq!(
            dev.stored.loaded(),
            (1, 0),
            "one layer, then the budget is used"
        );
        assert!(dev.background(half, &|| false).unwrap());
        assert_eq!(dev.stored.loaded(), (2, 0));
        let log =
            |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
        let before = log(&dev);
        let cached = dev.controls().unwrap();
        assert_eq!(log(&dev), before, "no transfer right after a slice");
        assert!(cached.iter().any(|c| c.id == "keymap_1"));
        assert!(
            cached.iter().any(|c| c.id == "factory_reset"),
            "the reset's too"
        );
        dev.controls().unwrap();
        assert!(log(&dev) > before, "the next refresh reads the board");
        // everything loaded: nothing to do, and the next refresh reads the board again
        load_everything(&mut dev);
        assert!(!dev.background(half, &|| false).unwrap());
        assert!(!dev.cached);
    }

    /// `stop()` is checked before every transfer: at once, nothing is read; midway, the
    /// half-read layer is dropped, and the next slice reads it again whole.
    #[test]
    fn background_stops_between_transfers() {
        let mut replies = PASS.to_vec();
        replies.extend(&layer_replies(1)[..5]); // cut short after page 1
        replies.extend(layer_replies(1));
        let mut dev = sim(&replies);
        dev.controls().unwrap();
        let log =
            |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
        let before = log(&dev);
        let half = Duration::from_millis(500);
        assert!(!dev.background(half, &|| true).unwrap());
        assert_eq!(log(&dev), before, "stopped before the first transfer");
        let asked = std::cell::Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 5 // the sentinel and pages 0 and 1, each twice
        };
        assert!(!dev.background(half, &stop).unwrap());
        assert_eq!(
            dev.stored.loaded(),
            (0, 0),
            "the half-read layer is dropped"
        );
        assert!(dev.background(half, &|| false).unwrap());
        assert_eq!(dev.stored.layers[Layer::Base1.index()], Some([[0; 4]; 128]));
    }

    /// Idle time never opens the link, and a board error drops it, for the next command to
    /// reopen.
    #[test]
    fn background_needs_an_open_link_and_drops_it_on_an_error() {
        let mut dev = sim(&PASS);
        let half = Duration::from_millis(500);
        assert!(!dev.background(half, &|| false).unwrap());
        assert!(dev.link.is_none(), "not opened by idle time");
        dev.controls().unwrap();
        load_everything(&mut dev);
        dev.stored.macros[30] = None;
        assert!(
            dev.background(half, &|| false).is_err(),
            "no reply to the sentinel"
        );
        // one macro that can't be read forgets nothing, and layer 1's keys can be changed (#445)
        assert!(dev.link.is_some() && !dev.cached);
        assert_eq!(dev.stored.loaded(), (6, 49));
        FAIL_SET.set(Some(op::GET_REV));
        let lost = dev.background(half, &|| false);
        FAIL_SET.set(None);
        assert!(
            lost.is_err() && dev.link.is_none(),
            "a lost connection is dropped"
        );
    }

    /// #270's review: a command that cut a slice after a unit landed may be a refresh, so the
    /// `controls()` it brings reads the board, not the cache.
    #[test]
    fn controls_after_a_cut_slice_reads_the_board() {
        let mut replies = PASS.to_vec(); // detection
        replies.extend(["80010d", "", ""]); // macro 48 (slot index): empty, one page
        let mut changed = PASS.to_vec();
        changed[0] = "8701020202b4b4b4"; // brightness 2 on the board now
        replies.extend(changed);
        let mut dev = sim(&replies);
        dev.controls().unwrap();
        load_everything(&mut dev);
        dev.stored.macros[48] = None; // empty on the board: one page
        dev.stored.macros[49] = None; // the unit the Refresh cuts
        // the Refresh arrives after macro 48's three reads, at macro 49's first check
        let asked = std::cell::Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        assert!(dev.background(Duration::from_millis(500), &stop).unwrap());
        let log =
            |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
        let before = log(&dev);
        // the worker doesn't read after a cut slice; this is the Refresh's read
        let _ = dev.controls().unwrap();
        assert!(
            log(&dev) > before,
            "the Refresh after a cut slice made no transfer"
        );
    }

    /// Parks on its `at`-th GET until the test lets it go; counts GETs.
    struct Gated {
        inner: Fake,
        gets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        at: usize,
        reached: std::sync::mpsc::Sender<()>,
        go: std::sync::mpsc::Receiver<()>,
    }

    impl Transport for Gated {
        fn set(&mut self, report: &Report) -> io::Result<()> {
            self.inner.set(report)
        }
        fn get(&mut self) -> io::Result<Report> {
            let n = self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n == self.at {
                self.reached.send(()).unwrap();
                self.go.recv().unwrap();
            }
            self.inner.get()
        }
    }

    /// End to end through the real worker: the UI's Refresh arrives while the gate holds GET
    /// number `at`; the Refresh's list should show the board's new brightness (2), not the one
    /// read at detection (4).
    fn refresh_during_get(mut replies: Vec<&'static str>, at: usize) {
        use crate::worker::{Command, Update};
        let mut changed = PASS.to_vec();
        changed[0] = "8701020202b4b4b4"; // brightness 2 on the board now
        replies.extend(changed);
        let now = Now::default();
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel();
        let mut once = Some(Gated {
            inner: Fake {
                replies: replies.iter().map(|r| hex(r)).collect(),
                log: vec![],
                frames: vec![],
                board_led: None,
                now: now.clone(),
            },
            gets: gets.clone(),
            at,
            reached: reached_tx,
            go: go_rx,
        });
        let open = Box::new(move || once.take().ok_or_else(|| io::Error::other("reopened")));
        let mut dev = Ak820Max::new("sim".into(), open, FakeClock(now));
        dev.modes_key = format!("refresh-during-{}", std::process::id());
        dev.marks = load_marks(&dev.modes_key);
        dev.values = load_values(&dev.modes_key, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (utx, updates) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::worker::run(vec![Box::new(dev)], rx, move |u| {
                let _ = utx.send(u);
            })
        });
        reached
            .recv_timeout(Duration::from_secs(20))
            .expect("the gate");
        tx.send(Command::Refresh).unwrap();
        go.send(()).unwrap();
        let list = loop {
            match updates.recv_timeout(Duration::from_secs(20)).unwrap() {
                Update::Devices(list) if list.iter().any(|d| d.seq > 0) => break list,
                _ => {}
            }
        };
        let gets_at_refresh = gets.load(std::sync::atomic::Ordering::SeqCst);
        drop(tx);
        let brightness = list[0]
            .controls
            .iter()
            .find(|c| c.id == "brightness")
            .map(|c| c.kind.clone());
        let _ = worker.join();
        assert!(
            matches!(brightness, Some(Kind::Slider { value, .. }) if value == 2.0),
            "the Refresh showed the old brightness: {brightness:?}, GETs {gets_at_refresh}"
        );
    }

    /// Through the worker: a Refresh cuts a slice in its second unit (macro 2) after macro 1
    /// landed, and shows the board's new brightness.
    #[test]
    fn a_refresh_cutting_a_slice_shows_the_board() {
        let mut replies: Vec<&'static str> = IDENTIFY.to_vec();
        replies.extend(PASS); // detection: brightness 4
        replies.extend(layer_replies(6)); // six slices, a layer each
        replies.extend(["80010d", "", ""]); // macro 1, empty: the slice goes on to macro 2
        replies.push("80010d"); // macro 2's sentinel, where the gate parks
        refresh_during_get(replies, 2 + PASS.len() + 6 * 17 + 3 + 1);
    }

    /// Through the worker: a Refresh arriving during the last transfer of a one-layer slice (no
    /// unit cut at all) shows the board's new brightness.
    #[test]
    fn a_refresh_during_a_slices_last_transfer_shows_the_board() {
        let mut replies: Vec<&'static str> = IDENTIFY.to_vec();
        replies.extend(PASS); // detection: brightness 4
        replies.extend(layer_replies(1)); // layer 1: the gate parks in its 17th GET
        refresh_during_get(replies, 2 + PASS.len() + 17);
    }

    /// A set ends the cache: the `controls()` after it reads the board, even if it sent nothing.
    /// Not after a painted key, which changes only what the page holds: "Fill all" is 81 of them,
    /// and a read takes about a second (#712).
    #[test]
    fn a_set_ends_the_cached_controls() {
        let mut replies = PASS.to_vec();
        replies.extend(layer_replies(1));
        replies.extend(PASS);
        let mut dev = sim(&replies);
        dev.controls().unwrap();
        assert!(
            dev.background(Duration::from_millis(500), &|| false)
                .unwrap()
        );
        let log =
            |dev: &Ak820Max<Fake, FakeClock>| dev.link.as_ref().unwrap().0.transport.log.len();
        let before = log(&dev);
        for key in 0..3 {
            dev.set("keys", &Value::LedColor(key, [1, 2, 3])).unwrap();
            let c = dev.controls().unwrap();
            let shown = c.iter().find_map(|c| match &c.kind {
                Kind::PerKey { colors, .. } => Some(colors[key]),
                _ => None,
            });
            assert_eq!(shown, Some(Some([1, 2, 3])));
        }
        assert_eq!(log(&dev), before, "a painted key reads nothing");
        // another change ends it, also with a painted key before the next read
        dev.set("keys", &Value::Bool(true)).unwrap_err();
        dev.set("keys", &Value::LedColor(0, [1, 2, 3])).unwrap();
        dev.controls().unwrap();
        assert!(log(&dev) > before, "read the board after a set");
        // and so does a read that failed: the board has no answer left
        dev.controls().unwrap_err();
        dev.set("keys", &Value::LedColor(0, [1, 2, 3])).unwrap();
        assert!(!dev.cached);
    }

    /// #270's review: a key whose layer our own write un-loaded (its read-back failed) loads that
    /// layer inside its own command and is written, rather than refused until idle time, which
    /// runs only after the batch. Not if anything else in the layer changed (#445).
    #[test]
    fn a_key_after_an_unload_mid_batch_is_written() {
        let f10 = format!("{}00004300", "0".repeat(96)); // page 3: F10 at slot 60
        let f11 = format!("{f10}00004400"); // and F11 at slot 61
        let mut replies = vec!["80010d"]; // layer 1, read whole inside the command
        for page in 0..8 {
            let p = if page == 3 { f10.as_str() } else { "" };
            replies.extend([p, p]);
        }
        replies.extend(page_reads(&f10)); // write_key_slot's pre-read
        replies.extend(page_reads(&f11)); // and its read-back
        let mut before = [[0; 4]; 128];
        before[60] = [0, 0, 0x73, 0]; // the batch's last key, as it was before its write
        let mut other = before;
        other[90] = [0, 0, 0x04, 0]; // something else has changed this one since
        for (before, ok) in [(before, true), (other, false)] {
            let mut dev = sim_with_layers(&replies);
            std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
            dev.stored.layers[Layer::Base1.index()] = None;
            dev.stored.unsure[Layer::Base1.index()] = Some((before, 60));
            let k = keymap_keys().iter().position(|(_, s)| *s == 61).unwrap();
            let f11_named = dev.actions.decode([0, 0, 0x44, 0], Layer::Base1, 61);
            let r = dev.set("keymap_1", &Value::Action(k, f11_named));
            if ok {
                r.unwrap();
                assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT]);
                assert_eq!(
                    dev.stored.layers[Layer::Base1.index()].unwrap()[61],
                    [0, 0, 0x44, 0]
                );
            } else {
                let e = r.unwrap_err().to_string();
                assert!(e.contains("changed on the keyboard"), "{e}");
                assert!(sim_sets(&dev).is_empty());
                assert_eq!(dev.stored.unsure[Layer::Base1.index()], None);
            }
            let _ = std::fs::remove_dir_all(dev.backup_dir.as_ref().unwrap());
        }
    }

    /// #445: a failed read-back is what lets the next key read the layer itself.
    #[test]
    fn a_failed_read_back_lets_the_batch_go_on() {
        let page = |code: &str| format!("{}{code}", "0".repeat(96)); // slot 60
        let (f10, f11) = (page("00004300"), page("0000430000004400"));
        let f24 = page("0000730000004400");
        let mut replies = page_reads(&f10).to_vec(); // the first write's pre-read
        replies.extend(["80010d", &f11, &f10]); // its read-back, not the same twice
        replies.push("80010d"); // the layer, whole
        for n in 0..8 {
            let p = if n == 3 { f11.as_str() } else { "" };
            replies.extend([p, p]);
        }
        replies.extend(page_reads(&f11));
        replies.extend(page_reads(&f24));
        let mut dev = sim_with_layers(&replies);
        let dir = dev.backup_dir.clone().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let first = dev.write_slot(Layer::Base1, 61, [0, 0, 0x44, 0], None);
        assert!(first.unwrap_err().to_string().contains("no reliable reply"));
        dev.write_slot(Layer::Base1, 60, [0, 0, 0x73, 0], None)
            .unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT; 2]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// #445: the keyboard is read before an action it should have already is called done.
    #[test]
    fn an_action_that_is_already_so_is_read_first() {
        let page = |code: &str| format!("{}{code}", "0".repeat(96)); // slot 60
        for (now, same) in [("00004300", true), ("00007300", false)] {
            let now = page(now);
            let mut dev = sim_with_layers(&page_reads(&now)); // the page shows F10
            let r = dev.write_slot(Layer::Base1, 60, [0, 0, 0x43, 0], None);
            assert_eq!(r.is_ok(), same, "{r:?}");
            assert_eq!(page_requests(&dev).len(), 2);
            assert!(sim_sets(&dev).is_empty());
            let loaded = dev.stored.layers[Layer::Base1.index()].is_some();
            assert_eq!(loaded, same, "another one is loaded again for the page");
        }
    }

    /// A slice that stops with an error says so in the keymap readout, until a slice loads.
    #[test]
    fn a_load_error_shows_until_a_slice_loads() {
        let mut dev = sim(&PASS);
        dev.controls().unwrap();
        let state = dev.state.clone().unwrap();
        assert!(
            dev.background(Duration::from_millis(500), &|| false)
                .is_err()
        );
        let readout = |dev: &mut Ak820Max<Fake, FakeClock>| {
            let c = dev.assemble("1.13", &state);
            c.into_iter().find(|c| c.id == "keymap_state").unwrap().kind
        };
        let Kind::Readout(text) = readout(&mut dev) else {
            panic!("a readout")
        };
        assert!(text.starts_with("Loading stopped: "), "{text}");
        assert!(
            text.ends_with(". RGB GUI tries again within 30 seconds"),
            "{text}"
        );
        // and so does each layer that is off (#469)
        let c = dev.assemble("1.13", &state);
        let off: Vec<_> = c.iter().filter(|c| c.id.starts_with("keymap_")).collect();
        for c in off.iter().filter(|c| c.id != "keymap_state") {
            let why = c.unavailable.as_deref().unwrap_or_default();
            // the reason stands once, on the line above
            assert_eq!(
                why,
                "loading stopped; RGB GUI tries again within 30 seconds"
            );
            assert!(!c.enabled);
        }
        // a change to a layer behind the one that failed says so too
        let e = dev.load_layer(Layer::Base2).unwrap_err().to_string();
        assert!(
            e.starts_with("Layer 2 isn't loaded. Loading stopped: "),
            "{e}"
        );
        let mut dev2 = sim_with_layers(&layer_replies(1));
        dev2.load_error = dev.load_error.clone();
        assert!(
            dev2.background(Duration::from_millis(500), &|| false)
                .unwrap()
        );
        assert_eq!(dev2.load_error, None);
    }

    /// The inline loads #270 added, pinned by its fix check: a batch after a refused pre-read
    /// or a reopen, a used macro read and backed up inline, a failed inline read dropping
    /// the link and backing up nothing, a mode change through an inline tap-layer read.
    mod inline_loads {
        use super::*;

        const F10: [u8; 4] = [0, 0, 0x43, 0];
        const F11: [u8; 4] = [0, 0, 0x44, 0];
        const F12: [u8; 4] = [0, 0, 0x45, 0];

        /// Page 3 (slots 48..64) as hex, with `entries` set.
        fn page3(entries: &[(u8, [u8; 4])]) -> String {
            let mut bytes = [0u8; 64];
            for (slot, code) in entries {
                let off = usize::from(slot - 48) * 4;
                bytes[off..off + 4].copy_from_slice(code);
            }
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }

        /// A whole layer read: the sentinel, then each page twice; page 3 is `p3`, page 0 is `p0`.
        fn whole_layer<'a>(p0: &'a str, p3: &'a str) -> Vec<&'a str> {
            let mut r = vec!["80010d"];
            for page in 0..8 {
                let p = match page {
                    0 => p0,
                    3 => p3,
                    _ => "",
                };
                r.extend([p, p]);
            }
            r
        }

        /// Idle time after a batch: one layer or macro. A key change on a layer that isn't loaded
        /// is refused before it (#445).
        fn idle_loads_one(dev: &mut Ak820Max<Fake, FakeClock>) {
            let b = dev.actions.decode(F12, Layer::Base1, 61);
            let first = dev.stored.layers[Layer::Base1.index()].is_none();
            if first {
                let e = dev.set("keymap_1", &Value::Action(key(61), b)).unwrap_err();
                assert!(e.to_string().contains("still loading"), "{e}");
            }
            assert!(dev.background(Duration::ZERO, &|| false).unwrap());
        }

        fn key(slot: u8) -> usize {
            keymap_keys().iter().position(|(_, s)| *s == slot).unwrap()
        }

        /// Finding 2, the real sequence: key A's pre-read finds the page changed (layer 1 un-loaded),
        /// the worker's read-back reads the board (and loads nothing), idle time loads it, then key B
        /// is written.
        #[test]
        fn refused_pre_read_then_read_back_then_next_key_is_written() {
            let changed = page3(&[(60, F10), (61, F11)]); // F11 appeared at 61 on the keyboard
            let after_b = page3(&[(60, F10), (61, F12)]);
            let mut replies: Vec<&str> = Vec::new();
            replies.extend(page_reads(&changed)); // key A's pre-read: differs from the cache
            replies.extend(PASS); // the worker's read-back after key A
            replies.extend(whole_layer("", &changed)); // idle time: layer 1 read whole
            replies.extend(page_reads(&changed)); // key B's pre-read
            replies.extend(page_reads(&after_b)); // and its read-back
            let mut dev = sim_with_layers(&replies);
            std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
            let a = dev.actions.decode(F12, Layer::Base1, 60);
            let e = dev.set("keymap_1", &Value::Action(key(60), a)).unwrap_err();
            assert!(e.to_string().contains("reloading"), "{e}");
            assert!(dev.stored.layers[Layer::Base1.index()].is_none());
            dev.controls().unwrap();
            assert!(
                dev.stored.layers[Layer::Base1.index()].is_none(),
                "a refresh never loads"
            );
            idle_loads_one(&mut dev);
            let b = dev.actions.decode(F12, Layer::Base1, 61);
            dev.set("keymap_1", &Value::Action(key(61), b)).unwrap();
            assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT], "only key B's SET");
            let map = dev.stored.layers[Layer::Base1.index()].unwrap();
            assert_eq!((map[60], map[61]), (F10, F12));
            let _ = std::fs::remove_dir_all(dev.backup_dir.as_ref().unwrap());
        }

        /// Finding 2 after a reopen: key A's SET fails with an OS error (link dropped), the read-back
        /// reopens (caches emptied, backup folder forgotten), idle time loads layer 1, and key B backs it
        /// up whole into a new folder under the sim's own data folder, and is written.
        #[test]
        fn a_reopen_mid_batch_then_the_next_key_is_written() {
            let base_s: &'static str = Box::leak(page3(&[(60, F10)]).into_boxed_str());
            let after_s: &'static str = Box::leak(page3(&[(60, F10), (61, F12)]).into_boxed_str());
            let first: Vec<&'static str> = page_reads(base_s).to_vec(); // key A's pre-read, then its SET fails
            let mut second: Vec<&'static str> = PASS.to_vec(); // the read-back after the reopen
            second.extend(whole_layer("", base_s));
            second.extend(page_reads(base_s));
            second.extend(page_reads(after_s));
            let mut dev = sim_reopening(vec![Some(first), Some(second)]);
            dev.link().unwrap();
            let mut map = [[0u8; 4]; 128];
            map[60] = F10;
            dev.stored.layers[Layer::Base1.index()] = Some(map);
            let dir1 = dev.reset_root.join("first");
            std::fs::create_dir_all(&dir1).unwrap();
            dev.backup_dir = Some(dir1.clone());
            FAIL_SET.with(|f| f.set(Some(op::SET_KEY_SLOT)));
            let a = dev.actions.decode(F12, Layer::Base1, 60);
            let e = dev.set("keymap_1", &Value::Action(key(60), a)).unwrap_err();
            FAIL_SET.with(|f| f.set(None));
            assert!(e.raw_os_error().is_some(), "{e}");
            assert!(dev.link.is_none(), "an OS error drops the link");
            dev.controls().unwrap(); // the read-back reopens
            assert!(dev.backup_dir.is_none() && dev.stored.loaded() == (0, 0));
            idle_loads_one(&mut dev);
            let b = dev.actions.decode(F12, Layer::Base1, 61);
            dev.set("keymap_1", &Value::Action(key(61), b)).unwrap();
            assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT]);
            let dir2 = dev.backup_dir.clone().unwrap();
            assert!(dir2.starts_with(&dev.reset_root), "{}", dir2.display());
            let saved = std::fs::read(dir2.join(format!("{}.bin", Layer::Base1.id()))).unwrap();
            assert_eq!(saved.len(), 512, "the whole layer, as loaded");
            assert_eq!(
                &saved[240..244],
                &F10,
                "slot 60 as the board had it before key B"
            );
            let _ = std::fs::remove_dir_all(&dev.reset_root);
        }

        /// #335: a restore reads a used (four-page) macro right before it replaces it, and backs up
        /// that one whole, not the one loaded before.
        #[test]
        fn a_restored_macro_backs_up_what_it_replaces() {
            let used = format!("{:0<128}", "010004b2043200000000");
            let zero = "00".repeat(64);
            let press = |down| Step::Key {
                usage: 0x0007_0004,
                down,
            };
            let steps = vec![press(true), press(false)];
            let blob = encode_macro_steps(1, &steps).unwrap();
            let mut full = blob.clone();
            full.resize(MACRO_BYTES, 0);
            let pages: Vec<String> = (0..4)
                .map(|p| {
                    full[p * 64..p * 64 + 64]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect()
                })
                .collect();
            let mut replies: Vec<&str> = vec!["80010d", &used, &used, "80010d"];
            replies.extend([zero.as_str(); 6]);
            for p in &pages {
                replies.extend(["80010d", p.as_str(), p.as_str()]);
            }
            let mut dev = sim_with_layers(&replies);
            let dir = dev.backup_dir.clone().unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            dev.stored.macros[7] = Some(vec![0; MACRO_BYTES]); // empty when it was loaded
            assert!(dev.restore_write(RestoreWrite::Macro(7, 1, steps)).unwrap());
            assert!(
                sim_sets(&dev).iter().all(|op| *op == op::SET_MACRO) && !sim_sets(&dev).is_empty()
            );
            let saved = std::fs::read(dir.join("macro-08.bin")).unwrap();
            assert_eq!(saved.len(), MACRO_BYTES, "backed up whole");
            assert_eq!(
                &saved[..10],
                &hex("010004b2043200000000")[..10],
                "the old macro"
            );
            assert_eq!(
                decode_macro_steps(dev.stored.macros[7].as_ref().unwrap())
                    .unwrap()
                    .1
                    .len(),
                2
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Finding 2, the macro write's inline read failing: refused, nothing sent or backed up, the
        /// slot still not loaded.
        #[test]
        fn a_failed_inline_macro_read_writes_and_backs_up_nothing() {
            let mut dev = sim_with_layers(&["80010d", "01", "02"]); // page 0 differs between reads
            let dir = dev.backup_dir.clone().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let press = |down| Step::Key {
                usage: 0x0007_0004,
                down,
            };
            let m = Macro {
                name: "Macro 8".into(),
                repeat: Some(1),
                steps: Some(vec![press(true), press(false)]),
                bound: false,
            };
            let e = dev.set("macros", &Value::Macro(7, m)).unwrap_err();
            assert!(e.to_string().contains("no reply to 0x8b"), "{e}");
            assert!(sim_sets(&dev).is_empty(), "nothing sent");
            assert!(dev.stored.macros[7].is_none());
            assert_eq!(
                std::fs::read_dir(&dir).unwrap().count(),
                0,
                "nothing backed up"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Finding 2 through `plan_bindings`: a mod-tap change after idle time has loaded the tap layer, the
        /// binding write then using that read (no second read).
        #[test]
        fn a_mode_change_uses_the_tap_layer_idle_time_loaded() {
            let tapped = format!("{}00004300", "0".repeat(96)); // page 3 with F10 at slot 60
            let mut replies = whole_layer("", ""); // the tap layer, in idle time
            replies.extend(["8500", "9d03"]);
            replies.extend(page_reads(&tapped)); // layer 0: F10
            for _ in 1..=3 {
                replies.extend(page_reads("")); // the auxiliary slots, empty
            }
            replies.extend(page_reads("")); // the binding write's pre-read
            replies.extend(page_reads(&tapped)); // and its read-back
            let mut dev = sim_with_layers(&replies);
            load_everything(&mut dev);
            dev.stored.layers[Layer::Tap1.index()] = None;
            std::fs::create_dir_all(dev.backup_dir.as_ref().unwrap()).unwrap();
            idle_loads_one(&mut dev);
            dev.set("hall_mode", &Value::KeyValue(60, 4.0)).unwrap();
            assert_eq!(sim_sets(&dev), [op::SET_KEY_SLOT, op::SET_HALL_KEY]);
            let mut want: Vec<_> = (0..KEYMAP_PAGES).flat_map(|p| [(1, p); 2]).collect();
            want.extend(F10_LAYERS_0_TO_3);
            want.extend([(1, 3); 4]);
            assert_eq!(page_requests(&dev), want);
            assert_eq!(dev.host.hall[60].map(|k| k.mode), Some(MOD_TAP));
            assert_eq!(dev.stored.layers[Layer::Tap1.index()].unwrap()[60], F10);
            let _ = std::fs::remove_dir_all(dev.backup_dir.as_ref().unwrap());
        }

        /// The load-error readout on the real path: a slice fails (link dropped), the next refresh
        /// reopens and shows it, a slice that loads clears it.
        #[test]
        fn the_load_error_shows_after_a_reopen_and_clears_on_a_load() {
            let mut second = PASS.to_vec();
            second.extend(layer_replies(1));
            let mut dev = sim_reopening(vec![Some(PASS.to_vec()), Some(second)]);
            dev.controls().unwrap();
            FAIL_SET.set(Some(op::GET_REV)); // the connection is lost
            let lost = dev.background(Duration::from_millis(500), &|| false);
            FAIL_SET.set(None);
            assert!(lost.is_err() && dev.link.is_none());
            let readout = |c: Vec<Control>| match c
                .into_iter()
                .find(|c| c.id == "keymap_state")
                .unwrap()
                .kind
            {
                Kind::Readout(t) => t,
                k => panic!("{k:?}"),
            };
            let shown = readout(dev.controls().unwrap()); // reopens
            eprintln!("readout after the error: {shown:?}");
            assert!(shown.starts_with("Loading stopped: "), "{shown}");
            assert!(
                dev.background(Duration::from_millis(500), &|| false)
                    .unwrap()
            );
            let shown = readout(dev.controls().unwrap()); // cached, after a slice that loaded
            eprintln!("readout after a load: {shown:?}");
            assert!(!shown.starts_with("Loading stopped"), "{shown}");
        }

        /// A slice cut mid-layer leaves nothing half-loaded: the next slice reads the layer
        /// whole, and only that read lands in the cache and the backup.
        #[test]
        fn a_cut_slice_leaves_no_half_layer_for_a_write() {
            let p0a = "aa".repeat(64);
            let p0b = "bb".repeat(64);
            let p3 = page3(&[(60, F10)]);
            let after = page3(&[(60, F10), (61, F12)]);
            let mut replies: Vec<&str> = vec!["80010d", &p0a, &p0a, "", ""]; // cut after page 1
            replies.extend(whole_layer(&p0b, &p3));
            replies.extend(page_reads(&p3));
            replies.extend(page_reads(&after));
            let mut dev = sim(&replies);
            dev.link().unwrap();
            let dir = std::env::temp_dir().join(format!(
                "rgbgui-fixcheck-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dev.backup_dir = Some(dir.clone());
            let asked = std::cell::Cell::new(0);
            let stop = || {
                asked.set(asked.get() + 1);
                asked.get() > 5
            };
            assert!(!dev.background(Duration::from_millis(500), &stop).unwrap());
            assert_eq!(
                dev.stored.loaded(),
                (0, 0),
                "the half-read layer is dropped"
            );
            idle_loads_one(&mut dev);
            let b = dev.actions.decode(F12, Layer::Base1, 61);
            dev.set("keymap_1", &Value::Action(key(61), b)).unwrap();
            let map = dev.stored.layers[Layer::Base1.index()].unwrap();
            assert_eq!(
                map[0], [0xbb; 4],
                "page 0 from the whole read, not the cut one"
            );
            let saved = std::fs::read(dir.join(format!("{}.bin", Layer::Base1.id()))).unwrap();
            assert_eq!(&saved[..4], &[0xbb; 4]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    fn load_everything(dev: &mut Ak820Max<Fake, FakeClock>) {
        for layer in Layer::ALL {
            dev.stored.layers[layer.index()].get_or_insert([[0; 4]; 128]);
        }
        dev.stored.macros = vec![Some(vec![0; MACRO_BYTES]); usize::from(MACRO_SLOTS)];
        dev.shown_macros = dev.stored.macros.clone();
    }

    /// #574: what the last slice missed may have been read by a save since.
    #[test]
    fn a_load_error_goes_once_nothing_is_missing() {
        let mut dev = sim(&[]);
        load_everything(&mut dev);
        dev.load_error = Some("no reliable reply".into());
        let state = dev.state.clone().unwrap();
        let mut shown = |missing: bool| {
            if missing {
                dev.stored.macros[3] = None;
            }
            let controls = dev.assemble("1.13", &state);
            let row = controls.into_iter().find(|c| c.id == "keymap_state");
            match row.map(|c| c.kind) {
                Some(Kind::Readout(text)) => text,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(shown(false), "Loaded");
        let text = shown(true);
        assert!(text.starts_with("Loading stopped"), "{text}");
    }

    /// #243: the mark step reads the file fresh, and with the file unreadable a key this run
    /// doesn't know can't leave its mode (its old mark couldn't be made tentative first).
    #[test]
    fn mode_changes_read_the_marks_fresh_and_refuse_when_unreadable() {
        let f10 = format!("{}00004300", "0".repeat(96));
        let to_normal = |tap: bool| {
            let mut r = vec!["8500", "9d03"];
            r.extend(page_reads(&f10));
            if tap {
                r.extend(page_reads(&f10)); // layer 1 holds a tap at F10
            } else {
                r.extend(page_reads(""));
            }
            r.extend(page_reads(""));
            r.extend(page_reads(""));
            r
        };
        // unreadable, and F10 unknown this run: refused after the reads, nothing sent
        let key = format!("edges-unreadable-{}", std::process::id());
        let bad = [("60".to_string(), "zz".to_string())].into_iter().collect();
        crate::config::save_in(KEY_MODES, &key, &bad).unwrap();
        let mut dev = restarted(&key, &to_normal(false));
        let e = dev.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap_err();
        assert!(e.to_string().contains(".bak"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        // known this run (Normal): it goes through, the clear's failed save is harmless
        let mut dev = restarted(&key, &to_normal(false));
        dev.host.hall[60] = Some(HALL_DEFAULT);
        dev.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_HALL_KEY]);
        // known this run in mod-tap: leaving it would skip the tentative step, so refused
        let mut dev = restarted(&key, &to_normal(false));
        dev.host.hall[60] = Some(HallKey {
            mode: MOD_TAP,
            ..HALL_DEFAULT
        });
        let e = dev.set("hall_mode", &Value::KeyValue(60, 0.0)).unwrap_err();
        assert!(e.to_string().contains(".bak"), "{e}");
        assert!(sim_sets(&dev).is_empty());
        // fresh: a landed mark another board saved after this one loaded is downgraded first
        let key = format!("edges-fresh-{}", std::process::id());
        let mut dev = restarted(&key, &to_normal(true));
        let tapped = Mark {
            mode: MOD_TAP,
            landed: true,
        };
        restarted(&key, &[]).mark(60, tapped).unwrap(); // the other board
        assert_eq!(
            dev.marks.unwrap()[60],
            Mark::default(),
            "this one loaded before"
        );
        let mut taps = [[0u8; 4]; 128];
        taps[60] = [0, 0, 0x43, 0];
        dev.stored.layers[Layer::Tap1.index()] = Some(taps);
        let blocker =
            std::env::temp_dir().join(format!("rgbgui-test-edges-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        dev.backup_dir = Some(blocker.join("inside-a-file"));
        assert!(dev.set("hall_mode", &Value::KeyValue(60, 0.0)).is_err()); // at the tap's backup
        assert!(sim_sets(&dev).is_empty());
        let downgraded = Mark {
            landed: false,
            ..tapped
        };
        assert_eq!(load_marks(&key).unwrap()[60], downgraded);
        let _ = std::fs::remove_file(blocker);
    }

    /// #250's review: the fresh read is kept, so the Fn guard sees a landed mark another board
    /// saved mid-session. Re-picking that mode skips the tentative save; the record SET then
    /// fails after going out (the key's values go unknown), and an Fn remap must still be refused.
    #[test]
    fn a_mark_read_fresh_keeps_the_fn_guard() {
        let f10 = format!("{}00004300", "0".repeat(96));
        let mut replies = vec!["8500", "9d03"];
        replies.extend(page_reads(&f10)); // layer 0: F10
        replies.extend(page_reads(&f10)); // layer 1 holds its tap already: no row write
        replies.extend(page_reads(""));
        replies.extend(page_reads(""));
        let key = format!("fresh-fn-{}", std::process::id());
        let mut dev = restarted(&key, &replies);
        let tapped = Mark {
            mode: MOD_TAP,
            landed: true,
        };
        restarted(&key, &[]).mark(60, tapped).unwrap(); // the other board
        FAIL_SET.with(|f| f.set(Some(op::SET_HALL_KEY)));
        let r = dev.set("hall_mode", &Value::KeyValue(60, 4.0));
        FAIL_SET.with(|f| f.set(None));
        assert!(r.is_err());
        assert!(dev.host.hall[60].is_none(), "unknown after a failed record");
        let k = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        let fn_named = dev.actions.decode([0x0A, 0x01, 0, 0], Layer::Base1, 60);
        let e = dev
            .set("keymap_1", &Value::Action(k, fn_named))
            .unwrap_err();
        let named = "The \"F10\" key may be in a toggle, mod-tap or DKS mode: ";
        assert!(e.to_string().starts_with(named), "{e}");
        let _ = restarted(&key, &[]).mark(60, Mark::default());
    }

    /// A macro write whose read-back fails un-loads its slot (#243); the read-back after the
    /// set doesn't reload it, the next idle slice does (#255).
    #[test]
    fn idle_time_reloads_a_macro_its_set_unloaded() {
        let mut replies = ["80010d", "", ""].repeat(2); // empty, as loaded: read twice
        replies.extend(["80010d", "01", "02"]); // the read-back: unreliable page 0
        replies.extend(PASS); // the set's read-back
        replies.extend(["80010d", "", ""]); // slot 4's page 0, empty: no more pages
        let mut dev = sim_reopening(vec![Some(replies)]);
        dev.link().unwrap();
        load_everything(&mut dev);
        let dir = std::env::temp_dir().join(format!(
            "rgbgui-test-macro-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dev.backup_dir = Some(dir.clone());
        let press = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        let m = Macro {
            name: "Macro 4".into(),
            repeat: Some(1),
            steps: Some(vec![press(true), press(false)]),
            bound: false,
        };
        let e = dev.set("macros", &Value::Macro(3, m)).unwrap_err();
        assert!(dev.stored.macros[3].is_none() && dev.link.is_some(), "{e}");
        dev.controls().unwrap();
        assert!(dev.stored.macros[3].is_none(), "a refresh never loads");
        assert!(
            dev.background(Duration::from_millis(500), &|| false)
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(dev.stored.macros[3].is_some(), "reloaded in idle time");
    }

    /// The read-back after a set that switched to picture mode reads the stored picture, so
    /// the per-key grid fills at once; only detection skips it.
    #[test]
    fn a_read_back_into_picture_mode_reads_the_picture() {
        let mut replies = PASS.to_vec(); // detection, static
        let mut picture = PASS.to_vec();
        picture[0] = "870d020400000000";
        replies.extend(picture); // the read-back, now picture mode
        replies.push("80010d"); // the picture read's sentinel; its pages then run out
        let mut dev = sim_reopening(vec![Some(replies)]);
        dev.detected = false;
        dev.controls().unwrap();
        let _ = dev.set("no_such_control", &Value::Bool(true)); // stands in for the effect
        dev.controls().unwrap();
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        assert!(
            frames.iter().any(|f| f[0] == op::GET_USERPIC),
            "no picture read"
        );
        assert!(dev.picture_read);
    }

    #[test]
    fn set_skips_an_unchanged_lighting_write_after_a_fresh_read() {
        // brightness 4 again: one fresh 0x87 that still says brightness 4, then nothing sent
        let mut dev = sim(&["8701020402b4b4b4"]);
        dev.set("brightness", &Value::Number(4.0)).unwrap();
        assert!(sim_sets(&dev).is_empty());
        // the board changed since the last refresh (speed 3, brightness 3): re-encoded from
        // the fresh read, so the frame keeps the board's speed
        let mut dev = sim(&["8701030302b4b4b4"]);
        dev.set("brightness", &Value::Number(4.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_LEDPARAM]);
        let frame = *dev
            .link
            .as_ref()
            .unwrap()
            .0
            .transport
            .frames
            .last()
            .unwrap();
        assert_eq!(&frame[1..8], &[1, 3, 4, 2, 0xB4, 0xB4, 0xB4]);
        // the cache follows the write that landed, on top of the fresh read (#234)
        let led = dev.state.as_ref().unwrap().led;
        assert_eq!(
            (led.speed, led.brightness),
            (3, 4),
            "fresh speed, written brightness"
        );
    }

    #[test]
    fn set_reads_the_layer_fresh_before_a_layer_0_write() {
        // the keyboard went to layer 2 since the last refresh: a switch write is refused, and
        // the layer remembered
        let mut dev = sim(&["850400000000007a"]);
        let err = dev.set("hall_preset", &Value::Index(1)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(sim_sets(&dev).is_empty());
        assert_eq!(dev.state.as_ref().unwrap().profile, 4);
        // still on layer 1: the preset goes out
        let layer1 = "850000000000007a";
        let mut dev = sim(&[layer1, IDENTIFY[1], layer1]);
        dev.set("hall_preset", &Value::Index(1)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_HALL_PRESET]);
        // on layer 2, but the first read got the request back (#575)
        let mut dev = sim(&[layer1, IDENTIFY[1], "8504000000000076"]);
        dev.set("hall_preset", &Value::Index(1)).unwrap_err();
        assert!(sim_sets(&dev).is_empty());
    }

    #[test]
    fn the_global_options_work_on_either_key_layer() {
        // on key layer 2: the backlight and Win lock go out as on layer 1, with no layer read
        let layer2 = State {
            profile: 4,
            ..captured_state()
        };
        for (control, on) in [("backlight", false), ("win_lock", true)] {
            let r = encode_change(&layer2, &[], control, &Value::Bool(on)).unwrap();
            assert_eq!(r[0], op::SET_KBOPTION, "{control}");
            let mut dev = sim(&PASS[1..4]);
            dev.state = Some(layer2.clone());
            dev.set(control, &Value::Bool(on)).unwrap();
            assert_eq!(sim_sets(&dev), [op::SET_KBOPTION], "{control}");
        }
        let c = controls_for("1.13", &layer2, &Host::default());
        let enabled = |id: &str| c.iter().find(|c| c.id == id).expect(id).enabled;
        assert!(enabled("backlight") && enabled("win_lock") && !enabled("hall_preset"));
        let note = &c.iter().find(|c| c.id == "layer_settings").unwrap().kind;
        assert_eq!(
            note,
            &Kind::Readout("Preset, toggle, mod-tap and DKS: set on Layer 1".into())
        );
    }

    /// #755: rows appear and go with neither the preset nor the key layer, nor do their help
    /// texts, or the page would jump under the pointer once the keyboard has answered.
    #[test]
    fn the_switch_rows_keep_their_help() {
        let helps = |hall_preset, profile| {
            let state = State {
                hall_preset,
                profile,
                ..captured_state()
            };
            let c = controls_for("1.13", &state, &Host::default());
            c.into_iter()
                .filter(|c| c.group.as_deref() == Some("Switches"))
                .map(|c| (c.label, c.help))
                .collect::<Vec<_>>()
        };
        let custom = helps(CUSTOM_PRESET, 0);
        assert_eq!(custom, helps(0, 0));
        assert_eq!(custom, helps(CUSTOM_PRESET, 4));
        // the defaults they name are the ones a key's other values are set to
        let k = HALL_DEFAULT;
        for (label, mm) in [
            ("Actuation point", k.actuation + 1),
            ("Release point", k.release + 1),
            ("Rapid trigger, press", k.rt_press),
            ("Rapid trigger, release", k.rt_release),
        ] {
            let (_, help) = custom.iter().find(|(l, _)| l == label).unwrap();
            let default = format!("Default: {:.1}\u{a0}mm.", f32::from(mm) / 10.0);
            assert!(
                help.as_ref().unwrap().ends_with(&default),
                "{label}: {help:?}"
            );
        }
    }

    #[test]
    fn settings_writes_are_checked_and_skipped_when_unchanged() {
        let state = captured_state(); // debounce 1, sleep 120/120/1680/1680, layer 0
        assert!(unchanged_setting(&state, "debounce", &Value::Number(1.0)));
        assert!(unchanged_setting(&state, "layer", &Value::Index(0)));
        assert!(!unchanged_setting(&state, "sleep_bt", &Value::Number(3.0)));
        // deep sleep is a readout: no write for it
        assert!(encode_change(&state, &[], "deep_rf", &Value::Number(28.0)).is_err());
        let mut dev = sim(&["910001", "8500", "927800780090069006"]);
        dev.set("debounce", &Value::Number(1.0)).unwrap();
        dev.set("layer", &Value::Index(0)).unwrap();
        dev.set("sleep_rf", &Value::Number(2.0)).unwrap();
        assert!(sim_sets(&dev).is_empty(), "read fresh, nothing sent");
        let mut dev = sim(&["910001"]);
        dev.set("debounce", &Value::Number(3.0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_DEBOUNCE]);
        let mut l = link(&[]);
        let refused = [
            packet(op::SET_DEBOUNCE, &[0, 0]),
            packet(op::SET_DEBOUNCE, &[0, 11]),
            packet(op::SET_DEBOUNCE, &[1, 2]),
            packet(op::SET_PROFILE, &[1]),
            packet(op::SET_PROFILE, &[8]),
            packet(op::SET_SLEEP, &[]), // all four zero: never
            {
                let mut r = encode_sleep([120, 120, 1680, 1680]).unwrap();
                r[14] = 0x20; // 3616 s
                r[15] = 0x0E;
                r
            },
        ];
        for r in refused {
            assert_eq!(
                l.write(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{:02x?}",
                &r[..16]
            );
        }
        assert!(l.transport.log.is_empty());
        assert!(
            l.write(&encode_sleep([180, 120, 1680, 1680]).unwrap())
                .is_ok()
        );
        // a slot the board holds at 0 (never) is re-sent as 0; only the changed slot is limited
        let never = State {
            sleep: [120, 0, 1680, 1680],
            ..state.clone()
        };
        let r = encode_change(&never, &[], "sleep_bt", &Value::Number(3.0)).unwrap();
        assert_eq!(&r[8..16], &hex("b400000090069006")[..8]);
        assert!(encode_change(&never, &[], "sleep_rf", &Value::Number(0.0)).is_err());
    }

    #[test]
    fn settings_writes_read_their_register_fresh_first() {
        // the board's 2.4 GHz light sleep is 5 min, not the cached 2: a Bluetooth change keeps it
        let mut dev = sim(&["9278002c0190069006"]);
        dev.set("sleep_bt", &Value::Number(3.0)).unwrap();
        let link = &dev.link.as_ref().unwrap().0;
        assert_eq!(
            &link.transport.frames.last().unwrap()[..16],
            &hex("12000000000000edb4002c0190069006")[..16]
        );
        // the cache says debounce 1, the board says 3: setting 3 sends nothing
        assert_eq!(
            dev.state.as_ref().unwrap().sleep,
            [120, 300, 1680, 1680],
            "kept"
        );
        let mut dev = sim(&["910003"]);
        dev.set("debounce", &Value::Number(3.0)).unwrap();
        assert!(sim_sets(&dev).is_empty());
        assert_eq!(dev.state.as_ref().unwrap().debounce, 3, "kept");
        // the cache says layer 1, the board is on layer 2: choosing Layer 1 is a real write
        let mut dev = sim(&["8504"]);
        dev.set("layer", &Value::Index(0)).unwrap();
        assert_eq!(sim_sets(&dev), [op::SET_PROFILE]);
    }

    #[test]
    fn picture_mode_offers_its_three_pictures() {
        let state = captured_state();
        let picture = State {
            led: LedParam {
                mode: 13,
                speed: 2,
                brightness: 4,
                flags: 0x27, // a low nibble the picture frame must drop
                rgb: [0, 0xC8, 0xC8],
            },
            ..state.clone()
        };
        // picture 2: the option nibble as the vendor sends it, low nibble 0
        let r = encode_change(&picture, &[], "direction", &Value::Index(1)).unwrap();
        assert_eq!(&r[..9], &[7, 0x0D, 2, 4, 0x10, 0, 0xC8, 0xC8, 0x45]);
        assert!(encode_change(&picture, &[], "direction", &Value::Index(3)).is_err());
        let c = controls_for("1.13", &picture, &Host::default());
        let d = c.iter().find(|c| c.id.starts_with("direction@")).unwrap();
        assert_eq!(d.label, "Picture");
        assert!(
            d.enabled
                && matches!(&d.kind, Kind::Choice { options, index: Some(2) } if options.len() == 3) // flags 0x2_: picture 3
        );
    }

    #[test]
    fn writes_get_two_seconds_of_silence() {
        let mut l = link(&[PASS[0], PASS[0], PASS[0]]);
        l.query(&packet(op::GET_LEDPARAM, &[])).unwrap();
        let report =
            encode_change(&captured_state(), &[], "brightness", &Value::Number(3.0)).unwrap();
        l.write(&report).unwrap();
        l.query(&packet(op::GET_LEDPARAM, &[])).unwrap();
        l.write(&report).unwrap();
        l.write(&report).unwrap(); // back to back, as when the user drags a slider
        l.query(&packet(op::GET_LEDPARAM, &[])).unwrap();
        let log = &l.transport.log;
        let sets: Vec<_> = log
            .iter()
            .filter(|e| e.1 == 'S' && e.2 == op::SET_LEDPARAM)
            .map(|e| e.0)
            .collect();
        assert_eq!(sets.len(), 3);
        assert!(
            sets.windows(2).all(|w| w[1] - w[0] >= POST_SET),
            "SETs 2 s apart: {sets:?}"
        );
        for (i, e) in log
            .iter()
            .enumerate()
            .filter(|(_, e)| e.2 == op::SET_LEDPARAM)
        {
            let previous = log[i - 1].0;
            let next = log[i + 1].0;
            assert!(e.0 - previous >= PRE_SET, "quiet before a SET: {log:?}");
            assert!(next - e.0 >= POST_SET, "silence after a SET: {log:?}");
        }
    }

    #[test]
    fn opcodes_outside_the_allowlist_never_reach_the_wire() {
        // spec section 5: boot, erase, test, calibration, live travel, reset, key enable, RF boot
        // and the 2.4 GHz receiver opcodes, the other family's reset (01) and report rate (03)
        const NEVER: &[u8] = &[
            0x7F, 0x30, 0x31, 0x40, 0x41, 0xBA, 0xB0, 0xB1, 0xB2, 0x32, 0xC0, 0xC1, 0xAC, 0x2C,
            0x7A, 0x7B, 0x7C, 0x7D, 0x7E, 0x0A, 0x02, 0x1B, 0x1C, 0x1E, 0xF8, 0xAA, 0x0C, 0x09,
            0x10, 0x04, 0x0D, 0x0E, 0x14, 0x18, 0x19, 0x25, 0xA5, 0x27, 0x65, 0xE5, 0xF1, 0xF6,
            0xF7, 0xFB, 0xFC, 0xFD, 0xFE, 0x01, 0x03,
        ];
        let mut l = link(&[]);
        for &op in NEVER {
            let mut r = [0u8; REPORT_LEN];
            r[0] = op;
            assert_eq!(
                l.query(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{op:#04x}"
            );
            assert_eq!(
                l.write(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{op:#04x}"
            );
        }
        let read = packet(op::GET_LEDPARAM, &[]);
        assert!(l.write(&read).is_err(), "a read opcode is not a write");
        assert!(l.transport.log.is_empty());
    }

    #[test]
    fn only_the_vendor_interface_matches() {
        // Report descriptors read from this board's three interfaces.
        let vendor = [0x06, 0xff, 0xff, 0x09, 0x02, 0xa1, 0x01];
        let keyboard = [0x05, 0x01, 0x09, 0x06, 0xa1, 0x01];
        let multi = [0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01];
        assert!(is_vendor_node(Some(2), &vendor));
        assert!(!is_vendor_node(Some(0), &keyboard));
        assert!(!is_vendor_node(Some(1), &multi));
        assert!(!is_vendor_node(Some(1), &vendor), "interface must be 2 too");
    }

    #[test]
    fn key_slot_write_and_page_reads() {
        // F10 on layer 0 written back as itself: 13 00 3c … b0, action 00 00 43 00
        let r = encode_key_slot(0, 60, [0, 0, 0x43, 0]).unwrap();
        assert_eq!(&r[..13], &[0x13, 0, 60, 0, 0, 0, 0, 0xB0, 0, 0, 0x43, 0, 0]);
        assert!(
            encode_key_slot(8, 0, [0; 4]).is_none() && encode_key_slot(0, 128, [0; 4]).is_none()
        );
        let mut l = link(&[]);
        for (slot, action) in [(65, [0, 0, 0x29, 0]), (0, [0, 0, 0x04, 0]), (0, [0; 4])] {
            let r = encode_key_slot(0, slot, action).unwrap();
            assert_eq!(
                l.write(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "slot {slot}"
            );
        }
        assert!(l.transport.log.is_empty());
        assert!(
            l.write(&encode_key_slot(0, 65, [0x0A, 1, 0, 0]).unwrap())
                .is_ok(),
            "Fn back to Fn"
        );

        let rev = "801301000000007f";
        let ok = link(&[rev, PAGE3, PAGE3]);
        let mut ok = ok;
        assert_eq!(
            &read_page(&mut ok, op::GET_KEYMATRIX, 0, 3).unwrap()[..],
            &hex(PAGE3)[..]
        );
        assert_eq!(sent(&ok), [0x80, 0x89, 0x89]);
        assert!(
            read_page(&mut link(&[rev, rev, rev]), op::GET_KEYMATRIX, 0, 3).is_err(),
            "sentinel"
        );
        assert!(
            read_page(&mut link(&[rev, PAGE3, rev]), op::GET_KEYMATRIX, 0, 3).is_err(),
            "unstable"
        );
    }

    /// Layer 0, page 3 (slots 48..63) as read from the board and kept in the backup.
    const PAGE3: &str = concat!(
        "000041000000250000000c0000000e00000010000300e20000004200000026000000",
        "120000000f00000036000000e60000004300000027000000130000003300"
    );

    #[test]
    fn macro_pages_and_dangerous_variants() {
        // slot 49: repeat 1, A down 50 ms, A up 50 ms, end
        let blob = [0x01, 0x00, 0x04, 0xB2, 0x04, 0x32, 0, 0, 0, 0];
        let pages = encode_macro(49, &blob).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(
            &pages[0][..18],
            &hex("163100380100007f010004b204320000000000")[..18]
        );
        // every page the blob covers goes out: unsent pages keep their old bytes (#67)
        assert_eq!(encode_macro(49, &[0; MACRO_BYTES]).unwrap().len(), 5);
        let clear = encode_macro(49, &[0; 6]).unwrap();
        assert_eq!(clear.len(), 1, "a 6-byte empty blob clears with page 0");
        assert_eq!(&clear[0][..8], &hex("163100380100007f")[..8]);
        assert!(clear[0][8..].iter().all(|b| *b == 0));
        let long = encode_macro(0, &[1; 120]).unwrap();
        assert_eq!(
            long.iter().map(|p| (p[2], p[4])).collect::<Vec<_>>(),
            [(0, 0), (1, 0), (2, 1)]
        );
        assert!(encode_macro(MACRO_SLOTS, &blob).is_none());

        let mut l = link(&[]);
        let preset = |m, kd, ge| packet(op::SET_HALL_PRESET, &[m, kd, ge]);
        for bad in [preset(0, 1, 0), preset(0, 0, 1), preset(4, 0, 0)] {
            assert_eq!(
                l.write(&bad).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{:02x?}",
                &bad[..4]
            );
        }
        let mut hall = packet(op::SET_HALL_KEY, &[0, 1, 0, 14, 0, 60]);
        (hall[9], hall[10]) = (2, 2);
        assert!(l.write(&hall).is_err(), "dead zone 0");
        assert!(l.write(&preset(0, 0, 0)).is_ok() && l.transport.frames.len() == 1);
        let mut deep = preset(0, 0, 0);
        deep[5] = 1;
        assert!(l.write(&deep).is_err(), "0x1D bytes 4..7");
        assert!(!KEYS.iter().any(|k| k.led_index == 127));
        let mut good = hall;
        (good[16], good[25]) = (20, 36);
        assert!(payload_ok(&good));
        for (i, v, why) in [
            (1, 1, "an auxiliary layer"),
            (1, 5, "an auxiliary layer of key layer 2"),
            (2, 2, "another record type"),
            (3, 0x81, "mode bits beyond rapid trigger"),
            (4, 40, "actuation"),
            (5, 1, "apply to all keys"),
            (6, 127, "not a key"),
            (8, 40, "release"),
            (9, 1, "rapid trigger press"),
            (10, 26, "rapid trigger release"),
            (12, 1, "DKS field"),
            (18, 1, "gamepad pair"),
            (16, 0, "mod-tap time 0"),
            (16, 101, "mod-tap time over 1 s"),
            (25, 40, "dead zone"),
            (30, 1, "padding"),
        ] {
            let mut bad = good;
            bad[i] = v;
            assert!(!payload_ok(&bad), "{why}");
        }
        l.transport.frames.clear();
        l.transport.log.clear();
        let mut mode = packet(op::SET_LEDPARAM, &[66]);
        mode[8] = 0;
        assert!(l.write(&mode).is_err(), "mode 66");
        assert!(
            l.write(&packet(op::SET_KBOPTION, &[0, 0x80])).is_err(),
            "keyboard lock"
        );
        assert!(l.transport.log.is_empty());
        (hall[16], hall[25]) = (20, 36);
        assert_eq!(l.write(&preset(0, 0, 0)).map_err(|e| e.kind()), Ok(()));
        assert_eq!(l.write(&hall).map_err(|e| e.kind()), Ok(()));
    }

    #[test]
    fn hall_records_match_the_reviewed_bytes() {
        let f10 = HallKey {
            actuation: 14,
            release: 14,
            rt_press: 3,
            rt_release: 3,
            ..HALL_DEFAULT
        };
        let want = hex("1a000100 0e003c9a 0e030300 00000000 14000000 00000000 0024"
            .replace(' ', "")
            .as_str());
        assert_eq!(&encode_hall_key(0, 60, &f10).unwrap()[..], &want[..]);
        let want = hex("1a000100 12003c96 1c020200 00000000 14000000 00000000 0024"
            .replace(' ', "")
            .as_str());
        assert_eq!(
            &encode_hall_key(0, 60, &HALL_DEFAULT).unwrap()[..],
            &want[..]
        );
        assert_eq!(
            &encode_hall_preset(0).unwrap()[..8],
            &hex("1d000000000000e2")[..8]
        );
        assert!(encode_hall_preset(4).is_none());
        assert!(
            encode_hall_key(
                0,
                60,
                &HallKey {
                    dead_zone: 0,
                    ..HALL_DEFAULT
                }
            )
            .is_none()
        );
        assert!(
            encode_hall_key(
                0,
                60,
                &HallKey {
                    actuation: 40,
                    ..HALL_DEFAULT
                }
            )
            .is_none()
        );
        assert!(
            encode_hall_key(
                0,
                60,
                &HallKey {
                    rt_press: 1,
                    ..HALL_DEFAULT
                }
            )
            .is_none()
        );
    }

    #[test]
    fn host_state_drives_per_key_and_hall_controls() {
        let state = captured_state();
        let mut host = Host {
            upload_ready: false,
            edits: [(0, vec![None; 128])].into(),
            ..Host::default()
        };
        host.picture[0] = Some([1, 2, 3]);
        host.hall[60] = Some(HallKey {
            mode: 0x80,
            actuation: 14,
            rt_press: 3,
            ..HALL_DEFAULT
        });
        let c = controls_for("1.13", &state, &host);
        let find = |id: &str| c.iter().find(|c| c.id == id).unwrap().clone();
        assert!(
            find("keys").enabled && !find("keys_apply").enabled,
            "Apply greyed during the cooldown"
        );
        assert_eq!(
            find("keys_state").kind,
            Kind::Readout("Unsaved changes".into())
        );
        let Kind::PerKey { colors, .. } = find("keys").kind else {
            panic!()
        };
        assert_eq!((colors[0], colors[1]), (Some([1, 2, 3]), None));
        let value = |id: &str, slot: usize| match find(id).kind {
            Kind::PerKeyValue { values, .. } => values[slot],
            _ => panic!(),
        };
        assert!((value("hall_actuation", 60) - 1.5).abs() < 1e-6);
        assert!((value("hall_release", 60) - 2.9).abs() < 1e-6);
        assert!((value("hall_rt_press", 60) - 0.3).abs() < 1e-6);
        assert_eq!(value("hall_mode", 60), 1.0);
        assert!(
            value("hall_actuation", 0).is_nan(),
            "never written: unknown"
        );
    }

    #[test]
    fn hall_changes_convert_millimetres() {
        let d = HALL_DEFAULT;
        assert_eq!(hall_change(d, "hall_actuation", 1.5).unwrap().actuation, 14);
        assert_eq!(hall_change(d, "hall_actuation", 0.1).unwrap().actuation, 0);
        assert_eq!(hall_change(d, "hall_release", 3.7).unwrap().release, 36);
        assert_eq!(hall_change(d, "hall_rt_press", 0.2).unwrap().rt_press, 2);
        assert_eq!(
            hall_change(d, "hall_rt_release", 2.5).unwrap().rt_release,
            25
        );
        assert_eq!(hall_change(d, "hall_mode", 1.0).unwrap().mode, 0x80);
        assert_eq!(
            hall_change(HallKey { mode: 0x80, ..d }, "hall_mode", 0.0)
                .unwrap()
                .mode,
            0
        );
        for (c, v) in [
            ("hall_actuation", 3.8),
            ("hall_actuation", 0.0),
            ("hall_rt_press", 0.1),
            ("hall_mode", 6.0), // 2, 3 toggles, 4 mod-tap and 5 DKS (#137)
            ("hall_dks_start", 0.4),
            ("hall_dks_start", 2.6),
            ("hall_mt_time", 5.0),
            ("hall_mt_time", 1010.0),
            ("hall_mt_time", 15.0),
            ("hall_dks", 1.0),
        ] {
            assert_eq!(hall_change(d, c, v), None, "{c} {v}");
        }
        let mut picture = vec![None; 128];
        picture[89] = Some([9, 8, 7]);
        assert_eq!(
            picture_colors(&picture),
            None,
            "unknown keys are never sent as black"
        );
        fill_unknown(&mut picture, &[[1, 1, 1]; 128]);
        let colors = picture_colors(&picture).unwrap();
        assert_eq!(
            (colors[89], colors[0]),
            ([9, 8, 7], [1, 1, 1]),
            "set keys keep their colour"
        );
    }

    /// #341: the cable goes during a SET and is back at once. The board is identified again
    /// before anything else, after the 2 s silence, and the SET isn't sent a second time.
    #[test]
    fn a_replugged_board_is_identified_first_and_after_the_silence() {
        let mut dev = sim_reopening(vec![Some(vec![PASS[0]]), Some(PASS.to_vec())]);
        dev.link().unwrap();
        FAIL_SET.with(|f| f.set(Some(op::SET_LEDPARAM)));
        let e = dev.set("brightness", &Value::Number(3.0));
        FAIL_SET.with(|f| f.set(None));
        assert!(e.is_err() && dev.link.is_none(), "the dead link is closed");
        let silent_until = dev.pacing.last_transfer + POST_SET;
        dev.controls().unwrap(); // the worker's read after the write
        let log = &dev.link.as_ref().unwrap().0.transport.log;
        assert_eq!(log[0].2, op::IDENTIFY);
        assert!(log[0].0 >= silent_until, "{log:?}");
        assert!(log.iter().all(|t| t.2 != op::SET_LEDPARAM), "{log:?}");
    }

    #[test]
    fn a_resumed_link_keeps_the_pacing() {
        let now = Now::default();
        let fake = |replies: Vec<Report>| Fake {
            replies,
            log: vec![],
            frames: vec![],
            board_led: None,
            now: now.clone(),
        };
        let mut first = Link::new(fake(vec![]), FakeClock(now.clone()));
        let report =
            encode_change(&captured_state(), &[], "brightness", &Value::Number(3.0)).unwrap();
        first.write(&report).unwrap();
        let written = now.get();
        first
            .write_pages_from(&encode_userpic(&[[0; 3]; 128]), &[op::SET_USERPIC])
            .unwrap();
        let uploaded = first.pacing().last_upload.unwrap();
        // the link drops (an error); the next one resumes its pacing on the same clock
        let mut second = Link::resume(
            fake(vec![hex(PASS[0])]),
            FakeClock(now.clone()),
            first.pacing(),
        );
        second.query(&packet(op::GET_LEDPARAM, &[])).unwrap();
        assert!(second.transport.log[0].0 - written >= POST_SET);
        second
            .write_pages_from(&encode_userpic(&[[0; 3]; 128]), &[op::SET_USERPIC])
            .unwrap();
        let next_upload = second
            .transport
            .log
            .iter()
            .find(|e| e.2 == op::SET_USERPIC)
            .unwrap()
            .0;
        assert!(
            next_upload - uploaded >= UPLOAD_INTERVAL,
            "cooldown across links"
        );
    }

    #[test]
    fn uploads_are_paced() {
        let mut l = link(&[PASS[0]]);
        let pages = encode_userpic(&[[0; 3]; 128]);
        let up = [op::SET_USERPIC];
        l.write_pages_from(&pages, &up).unwrap();
        l.query(&packet(op::GET_LEDPARAM, &[])).unwrap();
        l.write_pages_from(&pages, &up).unwrap();
        let log = &l.transport.log;
        let page_times: Vec<_> = log
            .iter()
            .filter(|e| e.2 == op::SET_USERPIC)
            .map(|e| e.0)
            .collect();
        assert_eq!(page_times.len(), 14);
        for burst in page_times.chunks(7) {
            assert!(
                burst.windows(2).all(|w| w[1] - w[0] >= PAGE_GAP),
                "{burst:?}"
            );
        }
        assert!(
            page_times[7] - page_times[0] >= UPLOAD_INTERVAL,
            "one upload per 10 s"
        );
        let read = log.iter().position(|e| e.2 == op::GET_LEDPARAM).unwrap();
        assert!(
            log[read].0 - page_times[6] >= POST_SET,
            "silence after the last page"
        );
    }

    #[test]
    fn uploads_outside_their_allowlist_or_mixed_are_refused() {
        let mut l = link(&[]);
        let pages = encode_userpic(&[[0; 3]; 128]);
        let keymap: Vec<Report> = (0..9).map(|p| packet(0x09, &[0, 0xF8, 1, p])).collect();
        assert_eq!(
            l.write_pages(&keymap).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let mut mixed = pages.clone();
        mixed[3][0] = op::SET_LEDPARAM;
        assert!(l.write_pages(&mixed).is_err());
        assert!(l.write_pages(&[]).is_err());
        assert!(l.transport.log.is_empty());
    }

    /// Live, read-only: `cargo test -- --ignored ak820_live_read` with the keyboard plugged in.
    #[test]
    #[ignore = "needs the keyboard"]
    fn ak820_live_read() {
        let mut devices = probe().unwrap();
        assert_eq!(devices.len(), 1, "exactly one vendor interface");
        let controls = devices[0].controls().unwrap();
        assert_eq!(devices[0].name(), "AJAZZ AK820 MAX");
        for c in &controls {
            eprintln!("{:<12} {:?}", c.id, c.kind);
        }
    }

    /// Live write, a no-op: writes back the brightness just read and checks that the board
    /// reads back the same state. Runs only when `RGBGUI_LIVE_WRITE` names this test
    /// (`devices::live_write_opt_in`).
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_noop_write() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_noop_write",
        ) {
            return;
        }
        let mut devices = probe().unwrap();
        assert_eq!(devices.len(), 1, "exactly one vendor interface");
        let dev = &mut devices[0];
        let before = dev.controls().unwrap();
        let Some(Kind::Slider { value, .. }) = before
            .iter()
            .find(|c| c.id == "brightness")
            .map(|c| &c.kind)
        else {
            panic!("no brightness")
        };
        dev.set("brightness", &Value::Number(*value)).unwrap();
        // NaN (unknown per-key values) never equals itself, so compare the printed lists
        let after = dev.controls().unwrap();
        assert_eq!(
            format!("{after:?}"),
            format!("{before:?}"),
            "a no-op write changed the state"
        );
    }

    /// Live lighting and options writes, one SET per step, each read back; ends restored to the
    /// state it started from. Runs only when `RGBGUI_LIVE_WRITE` names this test. A failed transfer
    /// stops everything (the endpoint may have stalled); a wrong read-back stops the steps and
    /// restores.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_lighting_writes() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_lighting_writes",
        ) {
            return;
        }
        let nodes: Vec<_> = hidraw::find(VID, PID)
            .into_iter()
            .filter(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
            })
            .collect();
        assert_eq!(nodes.len(), 1, "exactly one vendor interface");
        let mut link = Link::new(
            Hidraw::open(&nodes[0]).unwrap(),
            SystemClock(Instant::now()),
        );
        identify(&mut link).unwrap();
        let baseline = read_state(&mut link).unwrap();
        let start = LedParam {
            mode: 1,
            speed: 2,
            brightness: 4,
            flags: 2,
            rgb: [0xb4; 3],
        };
        assert_eq!(
            (baseline.led, baseline.options[0]),
            (start, 0),
            "not at the expected baseline"
        );

        let led = |mode, speed, brightness, flags, rgb| LedParam {
            mode,
            speed,
            brightness,
            flags,
            rgb,
        };
        let b4 = [0xb4; 3];
        let blue = [0x20, 0x60, 0xC0];
        // (control, value, expected LEDPARAM, expected option bits) after the step
        let steps: &[(&str, Value, LedParam, u8)] = &[
            ("brightness", Value::Number(3.0), led(1, 2, 3, 2, b4), 0),
            ("brightness", Value::Number(4.0), led(1, 2, 4, 2, b4), 0),
            ("colour_mode", Value::Index(3), led(1, 2, 4, 3, b4), 0),
            ("colour", Value::Color(blue), led(1, 2, 4, 7, blue), 0),
            ("colour", Value::Color(b4), led(1, 2, 4, 7, b4), 0),
            ("colour_mode", Value::Index(2), led(1, 2, 4, 2, b4), 0),
            // breathing keeps its own store; the Fn session read it as 02 04 08 b4b4b4
            ("effect", Value::Index(1), led(2, 2, 4, 2, b4), 0),
            ("speed", Value::Number(3.0), led(2, 1, 4, 2, b4), 0),
            ("speed", Value::Number(2.0), led(2, 2, 4, 2, b4), 0),
            ("colour_mode", Value::Index(RAINBOW), led(2, 2, 4, 8, b4), 0),
            ("effect", Value::Index(0), led(1, 2, 4, 8, b4), 0),
            ("colour_mode", Value::Index(2), led(1, 2, 4, 2, b4), 0),
            (
                "backlight",
                Value::Bool(false),
                led(1, 2, 4, 2, b4),
                OPT_BACKLIGHT_OFF,
            ),
            ("backlight", Value::Bool(true), led(1, 2, 4, 2, b4), 0),
            (
                "win_lock",
                Value::Bool(true),
                led(1, 2, 4, 2, b4),
                OPT_WIN_LOCK,
            ),
            ("win_lock", Value::Bool(false), led(1, 2, 4, 2, b4), 0),
        ];
        let mut state = baseline.clone();
        let mut mismatch = None;
        for (control, value, want_led, want_opt) in steps {
            let report = encode_change(&state, &[], control, value).unwrap();
            eprintln!("SET {control} {value:?}: {:02x?}", &report[..9]);
            link.write(&report)
                .expect("SET failed: stop, the endpoint may have stalled");
            state = read_state(&mut link)
                .expect("read-back failed: stop, the endpoint may have stalled");
            eprintln!("    read {:02x?} options {:02x?}", state.led, state.options);
            if state.led != *want_led || state.options[0] != *want_opt {
                mismatch = Some(format!(
                    "{control} {value:?}: wanted {want_led:?}/{want_opt:#04x}, read {:?}/{:#04x}",
                    state.led, state.options[0]
                ));
                break;
            }
        }
        if mismatch.is_some() {
            // restore the start: lighting exactly as read, then options if they moved
            link.write(&encode_ledparam(&start).unwrap()).unwrap();
            state = read_state(&mut link).unwrap();
            if state.options != baseline.options {
                let o = baseline.options;
                link.write(&packet(op::SET_KBOPTION, &[0, o[0], o[1], o[2]]))
                    .unwrap();
                state = read_state(&mut link).unwrap();
            }
        }
        assert_eq!(state, baseline, "not back at the start");
        assert!(mismatch.is_none(), "{}", mismatch.unwrap());
    }

    /// Live keymap write, a no-op: F10 (layer 0, slot 60) written back as itself, its page read
    /// before and after. Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_keymap_noop() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_keymap_noop",
        ) {
            return;
        }
        let nodes: Vec<_> = hidraw::find(VID, PID)
            .into_iter()
            .filter(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
            })
            .collect();
        assert_eq!(nodes.len(), 1, "exactly one vendor interface");
        let mut link = Link::new(
            Hidraw::open(&nodes[0]).unwrap(),
            SystemClock(Instant::now()),
        );
        identify(&mut link).unwrap();
        let before = read_page(&mut link, op::GET_KEYMATRIX, 0, 3).unwrap();
        assert_eq!(
            &before[..],
            &hex(PAGE3)[..],
            "live page differs from the backup: not writing"
        );
        let f10: [u8; 4] = before[48..52].try_into().unwrap();
        assert_eq!(f10, [0, 0, 0x43, 0]);
        let report = encode_key_slot(0, 60, f10).unwrap();
        eprintln!("SET {:02x?}", &report[..12]);
        link.write(&report)
            .expect("SET failed: stop, the endpoint may have stalled");
        let after = read_page(&mut link, op::GET_KEYMATRIX, 0, 3).expect("read-back failed: stop");
        assert_eq!(
            &after[..],
            &before[..],
            "a no-op key write changed the page"
        );
        assert!(read_state(&mut link).is_ok(), "endpoint healthy afterwards");
    }

    /// Live Hall test: F10 to 1.5 mm, back to the defaults, preset back to comfort, the preset
    /// read after each step. Only while nobody types (it changes how keys actuate), and only
    /// when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_hall_key() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_hall_key",
        ) {
            return;
        }
        let nodes: Vec<_> = hidraw::find(VID, PID)
            .into_iter()
            .filter(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
            })
            .collect();
        assert_eq!(nodes.len(), 1, "exactly one vendor interface");
        let mut link = Link::new(
            Hidraw::open(&nodes[0]).unwrap(),
            SystemClock(Instant::now()),
        );
        identify(&mut link).unwrap();
        let preset = |link: &mut Link<Hidraw, SystemClock>| {
            get(link, op::GET_HALL_PRESET).expect("0x9D failed: stop")[1]
        };
        assert_eq!(preset(&mut link), 0, "not in comfort: not writing");
        let f10 = HallKey {
            actuation: 14,
            release: 14,
            rt_press: 3,
            rt_release: 3,
            ..HALL_DEFAULT
        };
        let steps = [
            encode_hall_key(0, 60, &f10).unwrap(),
            encode_hall_key(0, 60, &HALL_DEFAULT).unwrap(),
            encode_hall_preset(0).unwrap(),
        ];
        for report in &steps {
            eprintln!("SET {:02x?}", &report[..26]);
            link.write(report)
                .expect("SET failed: stop, the endpoint may have stalled");
            eprintln!("    preset {}", preset(&mut link));
        }
        assert_eq!(preset(&mut link), 0, "preset not back to comfort");
        assert!(read_state(&mut link).is_ok(), "endpoint healthy afterwards");
    }

    /// The corner-key picture for the per-key test: Esc, LCtrl, F12, Right in white.
    fn corner_picture() -> [[u8; 3]; 128] {
        let mut colors = [[0u8; 3]; 128];
        for slot in [0, 5, 72, 89] {
            colors[slot] = [0xFF; 3];
        }
        colors
    }

    /// A device on the real keyboard, with its keymaps and macros all loaded (about 25 s).
    fn live_device() -> Ak820Max<Hidraw, SystemClock> {
        let node = hidraw::find(VID, PID)
            .into_iter()
            .find(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
            })
            .expect("the keyboard, on its cable");
        let id = format!("live:{}", node.phys);
        let open = Box::new(move || reopen(&node));
        let mut dev = Ak820Max::new(id, open, SystemClock(Instant::now()));
        // the user's backups, also for `check`, which only reads and so has no live opt-in (#371)
        dev.reset_root = crate::devices::user_backup_root();
        // a refresh opens the link and reads the state; keymaps and macros load in idle time
        dev.controls().expect("read failed: stop");
        while dev
            .background(Duration::from_secs(5), &|| false)
            .expect("load failed: stop")
        {}
        assert!(dev.all_loaded());
        dev
    }

    /// Live #183, one step per run, named by `RGBGUI_AK820_STEP`:
    /// - `reset`: the backup, then the factory reset (the Bluetooth and 2.4 GHz pairings go)
    /// - `check`: reads only (it writes no frame), after the reset: is the board alive (layer 1's
    ///   Esc and Fn, the Fn layer populated), and every planned restore frame, whole, into
    ///   `restore-plan.txt` in the backup folder for the byte check; `restore` may skip some (a
    ///   key already so, the same picture, a guard's refusal), never add or reorder any
    /// - `restore`: those writes
    ///
    /// `reset` and `restore` run only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "resets the keyboard"]
    fn ak820_live_reset_step() {
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        if step != "check"
            && !crate::devices::live_write_opt_in(
                "devices::ajazz_ak820_max::tests::ak820_live_reset_step",
            )
        {
            return;
        }
        let mut dev = live_device();
        match step.as_str() {
            "reset" => {
                dev.set("factory_reset", &Value::Trigger)
                    .expect("reset failed: stop");
                let dir = latest_reset_backup(&dev.reset_root).expect("a backup");
                eprintln!("reset sent; backup in {}", dir.display());
            }
            "check" => {
                let base = dev.stored.layers[Layer::Base1.index()].unwrap();
                let fn_layer = dev.stored.layers[Layer::Fn.index()].unwrap();
                let set = fn_layer.iter().filter(|a| **a != [0; 4]).count();
                eprintln!(
                    "layer 1: Esc {:02x?}, Fn {:02x?}; Fn layer: {set} keys set",
                    base[0], base[65]
                );
                let dir = latest_reset_backup(&dev.reset_root).expect("a backup");
                let backup = ResetBackup::load(&dir).unwrap();
                let (link, _) = dev.link().unwrap();
                let now = read_state(link).unwrap();
                eprintln!("now: {now:?}");
                let (writes, skipped) = plan_restore(&backup, &now, &dev.stored);
                // every frame whole, one per line, for the byte check: `name hex64`
                let mut lines = Vec::new();
                for write in &writes {
                    match write {
                        RestoreWrite::Frame(name, f) => lines.push(format!("{name} {}", to_hex(f))),
                        RestoreWrite::Slot(layer, slot, code) => {
                            let f = layer.write(*slot, *code).expect("encodes");
                            lines.push(format!("{} slot {slot} {}", layer.id(), to_hex(&f)));
                        }
                        RestoreWrite::Macro(slot, repeat, steps) => {
                            let blob = encode_macro_steps(*repeat, steps).unwrap();
                            for page in encode_macro(*slot, &blob).unwrap() {
                                lines.push(format!("macro-{:02} {}", slot + 1, to_hex(&page)));
                            }
                        }
                        RestoreWrite::Picture(_, colors) => {
                            for page in encode_userpic(colors) {
                                lines.push(format!("picture {}", to_hex(&page)));
                            }
                        }
                    }
                }
                let plan = dir.join("restore-plan.txt");
                std::fs::write(&plan, lines.join("\n") + "\n").unwrap();
                for line in &lines {
                    eprintln!("{}", &line[..line.len().min(60)]);
                }
                eprintln!(
                    "{} writes, {} frames in {}; not restored: {skipped:?}",
                    writes.len(),
                    lines.len(),
                    plan.display()
                );
            }
            "restore" => {
                dev.set("factory_restore", &Value::Trigger)
                    .expect("restore stopped");
                eprintln!("{}; not restored: {}", dev.restore_note, dev.restore_left);
            }
            other => panic!("unknown step {other}"),
        }
    }

    fn live_link() -> Link<Hidraw, SystemClock> {
        let nodes: Vec<_> = hidraw::find(VID, PID)
            .into_iter()
            .filter(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
            })
            .collect();
        assert_eq!(nodes.len(), 1, "exactly one vendor interface");
        let mut link = Link::new(
            Hidraw::open(&nodes[0]).unwrap(),
            SystemClock(Instant::now()),
        );
        identify(&mut link).unwrap();
        link
    }

    #[test]
    fn corner_picture_matches_the_reviewed_pages() {
        let pages = encode_userpic(&corner_picture());
        let p0 = hex("0c00800100000072ffffff000000000000000000000000ffffff");
        assert_eq!(&pages[0][..26], &p0[..26]);
        assert_eq!(&pages[3][56..59], &[0xFF; 3]);
        assert_eq!(&pages[4][51..54], &[0xFF; 3]);
        let lit: usize = pages
            .iter()
            .map(|p| p[8..].iter().filter(|b| **b != 0).count())
            .sum();
        assert_eq!(lit, 12, "four keys × RGB");
    }

    /// Live per-key, part 1: picture mode, then the corner-key upload; the board is left
    /// showing it for the user to check. Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_perkey_show() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_perkey_show",
        ) {
            return;
        }
        let mut link = live_link();
        let start = read_state(&mut link).unwrap();
        let baseline = LedParam {
            mode: 1,
            speed: 2,
            brightness: 4,
            flags: 2,
            rgb: [0xb4; 3],
        };
        assert_eq!(
            (start.led, start.options[0]),
            (baseline, 0),
            "not at the expected baseline"
        );
        let select = encode_change(&start, &[], "effect", &Value::Index(12)).unwrap();
        eprintln!("SET {:02x?}", &select[..9]);
        link.write(&select)
            .expect("SET failed: stop, the endpoint may have stalled");
        let led = read_state(&mut link).expect("read-back failed: stop").led;
        assert_eq!(led.mode, 13, "picture mode not selected: {led:02x?}");
        let pages = encode_userpic(&corner_picture());
        for p in &pages {
            eprintln!("PAGE {:02x?}", &p[..8]);
        }
        link.write_pages(&pages)
            .expect("upload failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read after the upload failed: stop");
        eprintln!("read {:02x?}", after.led);
    }

    /// Live per-key, part 2: one 0x8C read of the picture (stale or faithful?), then back to the
    /// baseline. Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_perkey_readback_restore() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_perkey_readback_restore",
        ) {
            return;
        }
        let mut link = live_link();
        let before = read_state(&mut link).unwrap();
        assert_eq!(before.led.mode, 13, "not in picture mode");
        let picture: Vec<u8> = (0..6)
            .flat_map(|p| {
                read_page(&mut link, op::GET_USERPIC, 0, p).expect("0x8C read failed: stop")
            })
            .collect();
        let want: Vec<u8> = corner_picture().iter().flatten().copied().collect();
        eprintln!("0x8C faithful: {}", picture == want);
        eprintln!("0x8C first bytes {:02x?}", &picture[..24]);
        let baseline = LedParam {
            mode: 1,
            speed: 2,
            brightness: 4,
            flags: 2,
            rgb: [0xb4; 3],
        };
        link.write(&encode_ledparam(&baseline).unwrap())
            .expect("restore SET failed: stop");
        let after = read_state(&mut link).expect("read-back failed: stop");
        assert_eq!(after.led, baseline, "not back at the baseline");
    }

    /// F10 records for the switch-feel check: only the actuation point differs from the
    /// defaults (0.1 mm, then 3.5 mm, a margin below the 3.7 mm dead zone).
    fn f10_feel(actuation: u8) -> Report {
        encode_hall_key(
            0,
            60,
            &HallKey {
                actuation,
                ..HALL_DEFAULT
            },
        )
        .unwrap()
    }

    #[test]
    fn feel_frames_match_the_sent_bytes() {
        let shallow = hex("1a00010000003ca81c0202000000000014000000000000000024");
        let deep = hex("1a00010022003c861c0202000000000014000000000000000024");
        assert_eq!(&f10_feel(0)[..], &shallow[..]);
        assert_eq!(&f10_feel(34)[..], &deep[..]);
        assert!(
            f10_feel(34)[4] < f10_feel(34)[25],
            "actuation within the dead zone"
        );
    }

    /// Live switch-feel check, one step per run, chosen by `RGBGUI_AK820_STEP`:
    /// `shallow` (F10 at 0.1 mm), `deep` (F10 at 3.5 mm), `restore` (F10 defaults, then
    /// Comfort). The user presses F10 between steps. Runs only when `RGBGUI_LIVE_WRITE` names it.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_feel_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_feel_step",
        ) {
            return;
        }
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        let reports = match step.as_str() {
            "shallow" => vec![f10_feel(0)],
            "deep" => vec![f10_feel(34)],
            "restore" => vec![
                encode_hall_key(0, 60, &HALL_DEFAULT).unwrap(),
                encode_hall_preset(0).unwrap(),
            ],
            other => panic!("unknown step {other}"),
        };
        let mut link = live_link();
        assert_eq!(
            read_state(&mut link).unwrap().profile,
            0,
            "not on layer 0: not writing"
        );
        let mut preset = 0xFF;
        for report in &reports {
            eprintln!("SET {:02x?}", &report[..26]);
            link.write(report)
                .expect("SET failed: stop, the endpoint may have stalled");
            preset = get(&mut link, op::GET_HALL_PRESET).expect("0x9D failed: stop")[1];
            eprintln!("    preset {preset}");
        }
        if step == "restore" {
            assert_eq!(preset, 0, "preset not back to comfort");
        }
    }

    /// Live look check, one lighting SET per run, chosen by `RGBGUI_AK820_STEP`: `red`, `blue`,
    /// `rainbow`, `breathing`, `spectrum`, `wave`, `ripple`, `restore` (static yellow).
    /// Each is read back. Runs only when `RGBGUI_LIVE_WRITE` names it.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_look_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_look_step",
        ) {
            return;
        }
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        let baseline = LedParam {
            mode: 1,
            speed: 2,
            brightness: 4,
            flags: 2,
            rgb: [0xb4; 3],
        };
        let report = match step.as_str() {
            "red" => encode_change(&state, &[], "colour", &Value::Color([0xFF, 0, 0])),
            "blue" => encode_change(&state, &[], "colour", &Value::Color([0, 0, 0xFF])),
            "rainbow" => encode_change(&state, &[], "colour_mode", &Value::Index(RAINBOW)),
            "breathing" => encode_change(&state, &[], "effect", &Value::Index(1)),
            "spectrum" => encode_change(&state, &[], "effect", &Value::Index(2)),
            "wave" => encode_change(&state, &[], "effect", &Value::Index(3)),
            "ripple" => encode_change(&state, &[], "effect", &Value::Index(4)),
            "restore" => Ok(encode_ledparam(&baseline).unwrap()),
            other => panic!("unknown step {other}"),
        }
        .unwrap();
        eprintln!("SET {:02x?}", &report[..9]);
        link.write(&report)
            .expect("SET failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read-back failed: stop").led;
        eprintln!("read {after:02x?}");
        assert_eq!(
            &report[1..8],
            &[
                after.mode,
                after.speed,
                after.brightness,
                after.flags,
                after.rgb[0],
                after.rgb[1],
                after.rgb[2]
            ]
        );
    }

    /// Layer 0 and the Fn layer as read from the board on 2026-12-21 (slots 0..95; 96..127 are
    /// zero), byte for byte the vendor defaults.
    const LAYER0_DUMP: &str = "000029000000350000002b00000039000000e1000000e00000003a0000001e000000140000000400000000000000000000003b0000001f0000001a000000160000001d000000e30000003c0000002000000008000000070000001b000000e20000003d00000021000000150000000900000006000000000000003e00000022000000170000000a00000019000000000000003f000000230000001c0000000b000000050000002c0000004000000024000000180000000d000000110000000000000041000000250000000c0000000e00000010000300e20000004200000026000000120000000f00000036000000e60000004300000027000000130000003300000037000a0100000000440000002d0000002f0000003400000038000000e4000000450000002e0000003000000000000000e500000050000000000000002a00000031000000280000005200000051000000000000004c0000004b0000004e0000004d0000004f000300e9000300ea0000000000000000000000000000000000";
    const FN_DUMP: &str = "000000000d06800000000000000000000000000000000000030083010d0600000e0000000000000000000000000000000300ea000d0601000e00010000000000000000000a0300000300e9000d0602000e000200000000000a090000000000000300e200000000000e000500000000000a190000000000000300b7000000000000000000000000000a200000000000000300b6000000000000000000000000000a2100000a0200000300cd000000000000000000000000000a220000000000000300b500000000000000000000000000000000000000000003008a010000000000000000000000000000000000000000030023020000000000000000000000000000000000000000030094010d03010000000000000000000000000000000000030092010d0302000000000000000000000000000d050000000000000a0800000d010000000000000d0201000d0202000000000000004a000000460000004800000049000d050100000000000000000000000000000000000000000000000000";

    fn dump_map(hexstr: &str) -> Keymap {
        let mut map = [[0u8; 4]; 128];
        for (i, c) in (0..hexstr.len()).step_by(8).enumerate() {
            for j in 0..4 {
                map[i][j] = u8::from_str_radix(&hexstr[c + 2 * j..c + 2 * j + 2], 16).unwrap();
            }
        }
        map
    }

    #[test]
    fn actions_round_trip_the_real_keymaps() {
        let mut actions = Actions::default();
        for (layer, map) in [
            (Layer::Base1, dump_map(LAYER0_DUMP)),
            (Layer::Fn, dump_map(FN_DUMP)),
        ] {
            for (slot, code) in map.iter().enumerate() {
                let action = actions.decode(*code, layer, slot as u8);
                assert_eq!(
                    actions.encode(&action, layer, slot as u8).unwrap(),
                    *code,
                    "{layer:?} slot {slot}"
                );
            }
        }
        let base = dump_map(LAYER0_DUMP);
        let fn_map = dump_map(FN_DUMP);
        let mut a = actions.clone();
        assert_eq!(
            a.decode(base[0], Layer::Base1, 0),
            Action::Keys(vec![0x0007_0029])
        ); // Esc
        assert_eq!(
            a.decode(base[53], Layer::Base1, 53),
            Action::Keys(vec![0x000C_00E2])
        ); // knob: Mute
        assert_eq!(a.decode(base[65], Layer::Base1, 65), Action::Named(2)); // Fn
        assert_eq!(
            a.decode(base[10], Layer::Base1, 10),
            Action::Named(DISABLED)
        );
        assert_eq!(a.decode(fn_map[0], Layer::Fn, 0), Action::Named(BASE_LAYER));
        assert_eq!(a, actions, "nothing new appended on a second decode");
        let options = actions.options(Layer::Fn);
        assert!(
            options
                .iter()
                .any(|o| o == "Fn + Up function (0D 02 01 00)"),
            "brightness up keeps its code"
        );
        assert_eq!(
            options.len(),
            NAMED.len() + MACRO_OPTIONS + actions.unnamed.len()
        );
        assert_eq!(options[NAMED.len()], "Macro 1 (repeat)");
    }

    /// #946: on key layers 1 and 2, for every key and the knob, what the vendor's defaults have.
    #[test]
    fn a_keys_own_function_is_the_factory_code() {
        let mut a = Actions::default();
        let base = dump_map(LAYER0_DUMP);
        let own = Action::Named(BASE_LAYER);
        assert_eq!(keymap_keys().len(), 84);
        for layer in [Layer::Base1, Layer::Base2] {
            for (key, slot) in keymap_keys() {
                let code = a.encode(&own, layer, slot).unwrap();
                assert_eq!(code, base[usize::from(slot)], "{layer:?} {}", key.label);
                assert!(
                    layer
                        .write(slot, code)
                        .is_some_and(|r| layer.write_ok(&r).is_ok())
                );
                // the map shows the key again, not the option
                assert_ne!(a.decode(code, layer, slot), own);
            }
            assert!(a.encode(&own, layer, 10).is_err(), "no key there");
            assert_eq!(a.options(layer)[BASE_LAYER], OWN_FUNCTION);
            assert!(!a.options(layer).contains(&"Base layer".into()));
        }
        assert_eq!(a.options(Layer::Fn)[BASE_LAYER], "Base layer");
        assert_eq!(a.encode(&own, Layer::Fn, 8).unwrap(), [0; 4]);
    }

    /// #1059: an action without a name isn't listed. Those are the ones a layer never takes.
    #[test]
    fn only_what_a_layer_always_refuses_has_no_name() {
        let mut a = Actions::default();
        // as `link` does: the Fn layer's own functions belong to that layer only (#1154)
        for (slot, code) in FN_FACTORY {
            a.decode(code, Layer::Fn, slot);
        }
        for layer in [
            Layer::Base1,
            Layer::Base2,
            Layer::Fn,
            Layer::Tap1,
            Layer::Dks3,
            Layer::Dks4,
        ] {
            for (i, name) in a.options(layer).iter().enumerate() {
                let no = |(_, slot): &(_, u8)| a.encode(&Action::Named(i), layer, *slot).is_err();
                let refused = keymap_keys().iter().all(no);
                assert_eq!(name.is_empty(), refused, "{layer:?} {i} {name}");
            }
        }
    }

    /// "Select all" with one key changed: only that one is written, Esc and Fn stop nothing.
    #[test]
    fn own_function_writes_only_the_keys_that_changed() {
        let base = dump_map(LAYER0_DUMP);
        let mut changed = base;
        changed[14] = [0, 0, 0x04, 0]; // W types A
        let page = |map: &Keymap, slot: u8| -> String {
            let page = usize::from(slot / 16) * 16;
            let bytes = map[page..page + 16].as_flattened();
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        };
        let mut pages = Vec::new();
        let mut now = changed;
        for (_, slot) in keymap_keys() {
            pages.push(page(&now, slot));
            if slot == 14 {
                now = base;
                pages.push(page(&now, slot)); // the read-back
            }
        }
        let replies: Vec<&str> = pages.iter().flat_map(|p| page_reads(p)).collect();
        let mut dev = sim_with_layers(&replies);
        let dir = dev.backup_dir.clone().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        dev.stored.layers[Layer::Base2.index()] = Some(changed);
        for i in 0..keymap_keys().len() {
            let own = Value::Action(i, Action::Named(BASE_LAYER));
            dev.set("keymap_2", &own).unwrap();
        }
        let frames = &dev.link.as_ref().unwrap().0.transport.frames;
        let sets: Vec<_> = frames.iter().filter(|f| f[0] == op::SET_KEY_SLOT).collect();
        assert_eq!(sets, [&hex("13040e00000000da00001a00")]);
        assert_eq!(dev.stored.layers[Layer::Base2.index()], Some(base));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn actions_refuse_what_the_keyboard_cant_store() {
        let a = Actions::default();
        let ctrl_c = Action::Keys(vec![0x0007_00E0, 0x0007_0006]);
        assert_eq!(
            a.encode(&ctrl_c, Layer::Base1, 60).unwrap(),
            [0, 0xE0, 0x06, 0]
        );
        assert_eq!(
            a.encode(&Action::Keys(vec![0x000C_00E9]), Layer::Fn, 60)
                .unwrap(),
            [3, 0, 0xE9, 0]
        );
        assert_eq!(
            a.encode(&Action::Named(NAMED.len() + 3 * 3 + 2), Layer::Base1, 60)
                .unwrap(),
            [9, 2, 3, 0]
        );
        for (action, layer) in [
            (Action::Named(DISABLED), Layer::Fn),
            (Action::Named(BASE_LAYER), Layer::Tap1),
            (Action::Keys(vec![0x0007_00E0, 0x000C_00E9]), Layer::Base1),
            (Action::Keys(vec![0x000C_00E9, 0x000C_00EA]), Layer::Base1),
            (Action::Keys(vec![0x0007_0004; 4]), Layer::Base1),
            (Action::Keys(vec![0x0007_00F0]), Layer::Base1),
            (Action::Named(NAMED.len() + MACRO_OPTIONS), Layer::Base1),
        ] {
            let e = a.encode(&action, layer, 60).unwrap_err().to_string();
            assert!(!e.contains("Named(") && !e.contains("Keys("), "{e}");
        }
    }

    #[test]
    fn macro_codec_matches_the_board_and_its_traps() {
        // slot 49 as written and read back live: A down 50 ms, A up 50 ms, repeat 1
        let blob = hex("010004b2043200000000");
        let (repeat, steps) = decode_macro_steps(&blob).unwrap();
        let a = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        assert_eq!(
            (repeat, steps.clone()),
            (1, vec![a(true), Step::Delay(50), a(false), Step::Delay(50)])
        );
        assert_eq!(encode_macro_steps(1, &steps).unwrap(), blob[..10].to_vec());
        assert_eq!(macro_size(&steps), 10);
        // long and zero delays, a leading delay, a button and a move
        let steps = vec![
            Step::Delay(200),
            Step::Button {
                button: 1,
                down: true,
            },
            Step::Delay(0),
            Step::Button {
                button: 1,
                down: false,
            },
            Step::Delay(70_000),
            Step::Move { dx: -5, dy: 7 },
        ];
        let enc = encode_macro_steps(2, &steps).unwrap();
        assert_eq!(
            enc,
            hex(
                "0200 0000c800 f080 0000 f000 ffff 00007111 f900fb07 0000 00000000"
                    .replace(' ', "")
                    .as_str()
            )[..28]
                .to_vec()
        );
        let (r, back) = decode_macro_steps(&enc).unwrap();
        assert_eq!(r, 2);
        assert_eq!(
            back,
            vec![
                Step::Delay(200),
                Step::Button {
                    button: 1,
                    down: true
                },
                Step::Button {
                    button: 1,
                    down: false
                },
                Step::Delay(65_535),
                Step::Delay(4_465),
                Step::Move { dx: -5, dy: 7 },
            ]
        );
        assert_eq!(macro_size(&steps), enc.len());
        for bad in [
            Step::Move { dx: 128, dy: 0 },
            Step::Key {
                usage: 0x000C_00E9,
                down: true,
            },
            Step::Scroll { dx: 0, dy: 1 },
        ] {
            assert!(encode_macro_steps(1, &[bad]).is_err(), "{bad:?}");
            assert_eq!(macro_size(&[bad]), usize::MAX);
        }
        // an old tail past the end marker doesn't count
        let mut tail = blob.to_vec();
        tail[12] = 0x55;
        assert_eq!(decode_macro_steps(&tail).unwrap().1.len(), 4);
        assert_eq!(decode_macro_steps(&hex("0100ee80")), None, "unknown record");
    }

    #[test]
    fn macro_size_limit_is_248_bytes() {
        // 2 (repeat) + 4 (end) + 2-byte events with inline delays
        let event = |n| {
            (0..n)
                .flat_map(|_| {
                    [
                        Step::Key {
                            usage: 0x0007_0004,
                            down: true,
                        },
                        Step::Delay(1),
                    ]
                })
                .collect::<Vec<_>>()
        };
        let fits = event(121);
        assert_eq!(macro_size(&fits), MACRO_MAX_BYTES);
        let mut l = link(&[]);
        let mut stored = Stored::new();
        let too_big = event(122);
        assert_eq!(macro_size(&too_big), MACRO_MAX_BYTES + 2);
        assert_eq!(
            write_macro(&mut l, &mut stored, 3, 1, &too_big)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(l.transport.log.is_empty());
    }

    fn page_hex(map: &Keymap, page: usize) -> String {
        map[page * 16..page * 16 + 16]
            .iter()
            .flatten()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn layers_and_macros_load_one_at_a_time_in_order() {
        let rev = "801301000000007f";
        let base = dump_map(LAYER0_DUMP);
        let fn_map = dump_map(FN_DUMP);
        let mut replies: Vec<String> = vec![rev.into()];
        // each page is read twice
        replies.extend((0..8).flat_map(|p| [page_hex(&base, p), page_hex(&base, p)]));
        replies.push(rev.into());
        replies.extend((0..8).flat_map(|p| [page_hex(&fn_map, p), page_hex(&fn_map, p)]));
        let r: Vec<&str> = replies.iter().map(String::as_str).collect();
        let mut l = link(&r);
        let mut stored = Stored::new();
        // one unit a call: layer 1, then Fn
        assert!(load_next(&mut l, &mut stored, &|| false).unwrap());
        assert_eq!(stored.loaded(), (1, 0));
        assert!(load_next(&mut l, &mut stored, &|| false).unwrap());
        assert_eq!(stored.layers[Layer::Base1.index()], Some(base));
        assert_eq!(stored.layers[Layer::Fn.index()], Some(fn_map));
        assert_eq!(stored.layers[Layer::Base2.index()], None);
        assert_eq!(stored.loaded(), (2, 0));
        assert_eq!(sent(&l).iter().filter(|o| **o == 0x89).count(), 16);
        assert_eq!(sent(&l).iter().filter(|o| **o == 0x90).count(), 16);
        // an empty macro is one page; a used one is four
        let zero = "00".repeat(64);
        let mut l = link(&[rev, &zero, &zero]);
        let never = || false;
        assert_eq!(
            read_macro(&mut l, 7, &never).unwrap(),
            Some(vec![0; MACRO_BYTES])
        );
        assert_eq!(sent(&l), [0x80, 0x8B, 0x8B]);
        let used = format!("{:0<128}", "010004b2043200000000");
        let mut l = link(&[
            rev, &used, &used, rev, &zero, &zero, &zero, &zero, &zero, &zero,
        ]);
        let blob = read_macro(&mut l, 7, &never).unwrap().unwrap();
        assert_eq!(blob.len(), MACRO_BYTES);
        assert_eq!(decode_macro_steps(&blob).unwrap().1.len(), 4);
        assert_eq!(
            sent(&l).iter().filter(|o| **o == 0x8B).count(),
            8,
            "4 pages, each twice"
        );
        // a page that differs between its two reads is refused
        let mut l = link(&[rev, &used, &zero]);
        assert!(read_macro(&mut l, 7, &never).is_err());
        // stopped after the used macro's first page: dropped, and nothing more is asked
        let asked = std::cell::Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 3 // the sentinel check and page 0's two reads, then stop
        };
        let mut l = link(&[rev, &used, &used]);
        assert_eq!(read_macro(&mut l, 7, &stop).unwrap(), None);
        assert_eq!(sent(&l), [0x80, 0x8B, 0x8B]);
    }

    #[test]
    fn key_writes_verify_before_and_after() {
        let rev = "801301000000007f";
        let base = dump_map(LAYER0_DUMP);
        let mut stored = Stored::new();
        stored.layers[0] = Some(base);
        let mut changed = base;
        changed[60] = [0, 0, 0x73, 0]; // F10 -> F24
        let before = page_hex(&base, 3);
        let after = page_hex(&changed, 3);
        // lands: pre-read (sentinel, page, page), the SET, post-read
        let mut l = link(&[rev, &before, &before, rev, &after, &after]);
        write_key_slot(&mut l, &mut stored, Layer::Base1, 60, [0, 0, 0x73, 0]).unwrap();
        assert_eq!(stored.layers[0].unwrap()[60], [0, 0, 0x73, 0]);
        let sets: Vec<u8> = l
            .transport
            .log
            .iter()
            .filter(|e| e.1 == 'S')
            .map(|e| e.2)
            .collect();
        assert_eq!(sets, [0x80, 0x89, 0x89, 0x13, 0x80, 0x89, 0x89]);
        // dropped by the firmware: the page reads back unchanged, which is an error
        let mut stored = Stored::new();
        stored.layers[0] = Some(base);
        let mut l = link(&[rev, &before, &before, rev, &before, &before]);
        let e = write_key_slot(&mut l, &mut stored, Layer::Base1, 60, [0, 0, 0x73, 0]);
        let e = e.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "a restore goes on");
        assert!(
            e.to_string()
                .starts_with("The \"F10\" key didn't keep its new action on \"Layer 1\";"),
            "{e}"
        );
        assert_eq!(
            stored.layers[0].unwrap()[60],
            base[60],
            "the cache follows the board"
        );
        // changed on the board since loading: refused before any SET, and reloaded later
        let mut stored = Stored::new();
        stored.layers[0] = Some(base);
        let mut l = link(&[rev, &after, &after]);
        assert!(write_key_slot(&mut l, &mut stored, Layer::Base1, 60, [0, 0, 0x73, 0]).is_err());
        assert!(!sent(&l).contains(&0x13));
        assert_eq!(stored.layers[0], None);
        // landed, but a neighbour on the same page changed too: an error
        let mut stored = Stored::new();
        stored.layers[0] = Some(base);
        let mut both = changed;
        both[61] = [0, 0, 0x04, 0];
        let both = page_hex(&both, 3);
        let mut l = link(&[rev, &before, &before, rev, &both, &both]);
        let err =
            write_key_slot(&mut l, &mut stored, Layer::Base1, 60, [0, 0, 0x73, 0]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Layer 1 changed on the keyboard; reloading"
        );
        assert!(!is_refusal(&err), "the key itself was written");
        assert_eq!(stored.layers[0], None, "61 isn't replaced unseen (#445)");
    }

    /// #461: the write after a read whose reply failed keeps its distance from that read.
    #[test]
    fn a_failed_read_counts_for_the_pacing() {
        let mut l = link(&[]);
        assert!(l.query(&packet(op::GET_LEDPARAM, &[])).is_err());
        let failed = l.clock.now();
        l.write(&packet(op::SET_DEBOUNCE, &[0, 1])).unwrap();
        assert_eq!(l.transport.log.last().unwrap().0, failed + PRE_SET);
    }

    #[test]
    fn macro_writes_pace_pages_and_verify_the_read_back() {
        let rev = "801301000000007f";
        let steps = live_macro();
        let blob = encode_macro_steps(1, &steps).unwrap();
        let mut full = blob.clone();
        full.resize(MACRO_BYTES, 0);
        let page = |p: usize| {
            full[p * 64..p * 64 + 64]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let pages: Vec<String> = (0..4).map(page).collect();
        // two SETs, then four double-read pages
        let mut replies: Vec<&str> = Vec::new();
        for p in &pages {
            replies.extend([rev, p.as_str(), p.as_str()]);
        }
        let mut l = link(&replies);
        let mut stored = Stored::new();
        write_macro(&mut l, &mut stored, 49, 1, &steps).unwrap();
        let sets: Vec<Duration> = l
            .transport
            .log
            .iter()
            .filter(|e| e.2 == op::SET_MACRO)
            .map(|e| e.0)
            .collect();
        assert_eq!(sets.len(), 2);
        assert!(sets[1] - sets[0] >= POST_SET, "2 s between macro pages");
        assert_eq!(
            decode_macro_steps(stored.macros[49].as_ref().unwrap())
                .unwrap()
                .1
                .len(),
            steps.len()
        );
        // a read-back that doesn't decode to the same macro is an error
        let mut wrong = full.clone();
        wrong[3] = 0x0a; // A down becomes A up
        let page = |p: usize| {
            wrong[p * 64..p * 64 + 64]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let bad: Vec<String> = (0..4).map(page).collect();
        let mut replies: Vec<&str> = Vec::new();
        for p in &bad {
            replies.extend([rev, p.as_str(), p.as_str()]);
        }
        let mut l = link(&replies);
        // without its steps: they can be something private, and a screen reader reads it out
        let e = write_macro(&mut l, &mut Stored::new(), 49, 1, &steps).unwrap_err();
        assert_eq!(
            e.to_string(),
            "macro 50 wasn't stored as it was sent; check its steps, then save it again"
        );
    }

    #[test]
    fn macro_and_slot_payloads_are_range_checked() {
        let mut l = link(&[]);
        let refused = [
            packet(op::SET_KEY_SLOT, &[0, 128]),
            packet(op::SET_FN_SLOT, &[0, 200]),
            packet(op::SET_MACRO, &[50, 0, 56, 1]), // slot 51
            packet(op::SET_MACRO, &[0, 5, 56, 1]),  // page 5
            packet(op::SET_MACRO, &[0, 0, 57, 1]),  // length
            packet(op::SET_MACRO, &[0, 0, 56, 2]),  // flag
        ];
        for r in refused {
            assert_eq!(
                l.write(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{:02x?}",
                &r[..5]
            );
        }
        assert!(l.transport.log.is_empty());
    }

    #[test]
    fn system_codes_only_go_back_where_they_came_from() {
        let mut a = Actions::default();
        let factory = a.decode([0x0A, 0x02, 0, 0], Layer::Fn, 41); // Fn+Space: factory reset held
        assert_eq!(
            a.encode(&factory, Layer::Fn, 41).unwrap(),
            [0x0A, 0x02, 0, 0]
        );
        assert!(
            a.encode(&factory, Layer::Fn, 60).is_err(),
            "not onto another Fn key"
        );
        assert!(
            a.encode(&factory, Layer::Base1, 41).is_err(),
            "not onto a base layer"
        );
        // #786: named by what it does; one nobody has tried keeps its code
        assert_eq!(a.options(Layer::Fn).last().unwrap(), "Factory reset (hold)");
        a.decode([0x0A, 0x22, 0, 0], Layer::Fn, 46);
        assert_eq!(
            a.options(Layer::Fn).last().unwrap(),
            "Fn + N function (0A 22 00 00)"
        );
        let bt = a.decode([0x0E, 0, 0, 0], Layer::Fn, 8);
        assert!(a.encode(&bt, Layer::Base2, 8).is_err());
        // the same code read from a second slot may go back to either
        let again = a.decode([0x0E, 0, 0, 0], Layer::Fn, 14);
        assert_eq!(again, bt);
        assert!(a.encode(&bt, Layer::Fn, 14).is_ok() && a.encode(&bt, Layer::Fn, 8).is_ok());
        // so it's no single key's, and neither is one from a base layer
        assert_eq!(a.options(Layer::Fn).last().unwrap(), "System 0E 00 00 00");
        a.decode([0x0A, 0x20, 0, 0], Layer::Base1, 34);
        assert_eq!(
            a.options(Layer::Base1).last().unwrap(),
            "System 0A 20 00 00"
        );
        assert_eq!(a.options(Layer::Fn).last().unwrap(), "", "not this layer's");
    }

    /// #913: a damaged file that is deleted, and its .bak put in its place a moment later. In a
    /// process of its own, as the tests share the file.
    #[test]
    fn a_refresh_doesnt_take_a_missing_file_for_an_empty_one() {
        const CHILD: &str = "RGBGUI_TEST_MISSING_KEY_MODES";
        if std::env::var_os(CHILD).is_none() {
            let name = "a_refresh_doesnt_take_a_missing_file_for_an_empty_one";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("devices::ajazz_ak820_max::tests::{name}"),
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let tapped = Mark {
            mode: MOD_TAP,
            landed: true,
        };
        let mut dev = sim(&[]);
        dev.mark(60, tapped).unwrap();
        dev.marks = None; // the file was damaged
        let path = crate::config::file_path(KEY_MODES).unwrap();
        let away = path.with_extension("away");
        std::fs::rename(&path, &away).unwrap();
        dev.assemble("1.13", &captured_state());
        assert_eq!(dev.marks, None);
        std::fs::rename(&away, &path).unwrap();
        dev.assemble("1.13", &captured_state());
        assert_eq!(dev.marks.unwrap()[60], tapped);
        // removed on purpose: the next change goes on without it
        dev.marks = None;
        std::fs::remove_file(&path).unwrap();
        dev.reload_marks();
        assert_eq!(dev.marks, Some([Mark::default(); 128]));
    }

    /// #852: the Fn layer's own functions can be put back after a restart, though the keyboard no
    /// longer holds them, each only on its own key.
    #[test]
    fn factory_fn_functions_are_offered_after_a_restart() {
        // the whole table is what the board held
        let mut read = Actions::default();
        for (slot, code) in dump_map(FN_DUMP).iter().enumerate() {
            read.decode(*code, Layer::Fn, slot as u8);
        }
        let mut dev = sim(&[]);
        dev.link().unwrap();
        assert_eq!(dev.actions, read);

        // only the Fn layer's map names them by their key: elsewhere a search for the key must
        // find nothing, so that the page says where keys are (#781)
        let (on_fn, on_1) = (
            dev.actions.options(Layer::Fn),
            dev.actions.options(Layer::Base1),
        );
        assert_eq!(on_fn.len(), on_1.len(), "an action is a position in both");
        for key in ["space", "backspace", "q", "v", "-", "=", "`", "\\"] {
            let found = on_1.iter().find(|o| o.to_lowercase().contains(key));
            assert_eq!(found, None, "{key}");
        }
        assert!(on_fn.iter().any(|o| o == "Fn + Q function (0E 00 00 00)"));
        let options = on_fn;
        for (name, code, slot) in [
            ("Win key lock", [0x0A, 0x03, 0, 0], 17),
            ("Fn + W function (0E 00 01 00)", [0x0E, 0, 1, 0], 14),
        ] {
            let action = Action::Named(options.iter().position(|o| o == name).expect(name));
            let on = |layer, slot| dev.actions.encode(&action, layer, slot);
            assert_eq!(on(Layer::Fn, slot).unwrap(), code);
            let e = on(Layer::Fn, slot + 1).unwrap_err().to_string(); // another key
            assert!(e.contains("A key combination"), "{e}");
            assert!(on(Layer::Base1, slot).is_err(), "Layer 1");
        }
        // read from the keyboard as well: still there once
        dev.actions.decode([0x0A, 0x03, 0, 0], Layer::Fn, 17);
        assert_eq!(dev.actions, read);

        // another firmware may use other codes: only what it holds
        let mut other = sim(&[]);
        let open = Fake {
            replies: vec![hex(IDENTIFY[0]), hex("801401000000007e")],
            log: vec![],
            frames: vec![],
            board_led: None,
            now: Now::default(),
        };
        let mut once = Some(open);
        other.open = Box::new(move || once.take().ok_or_else(|| io::Error::other("reopened")));
        assert_eq!(other.link().unwrap().1, "1.14");
        assert_eq!(other.actions, Actions::default());
    }

    #[test]
    fn knob_and_fn_layer_take_only_what_the_vendor_allows() {
        let mut l = link(&[]);
        let fn_code = [0x0A, 0x01, 0, 0];
        let held = [0x09, 0x02, 3, 0];
        let refused = [
            encode_key_slot(0, 53, fn_code).unwrap(),
            encode_key_slot(4, 90, [0x0A, 0x01, 0x01, 0]).unwrap(),
            encode_key_slot(0, 91, held).unwrap(),
            encode_fn_slot(60, fn_code).unwrap(),
            encode_fn_slot(90, [3, 0, 0xE9, 0]).unwrap(),
            encode_fn_slot(91, [0; 4]).unwrap(),
        ];
        for r in refused {
            assert_eq!(
                l.write(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{:02x?}",
                &r[..12]
            );
        }
        assert!(l.transport.log.is_empty());
        // the knob keeps ordinary bindings: a toggle macro, a consumer key
        assert!(
            l.write(&encode_key_slot(0, 53, [0x09, 0x01, 3, 0]).unwrap())
                .is_ok()
        );
        assert!(
            l.write(&encode_key_slot(0, 90, [3, 0, 0xE9, 0]).unwrap())
                .is_ok()
        );
    }

    #[test]
    fn macro_encoder_refuses_bad_buttons_and_usages_without_panicking() {
        for button in [0u8, 6, 16, 255] {
            assert!(
                encode_macro_steps(1, &[Step::Button { button, down: true }]).is_err(),
                "button {button}"
            );
        }
        for usage in [
            0x0007_0000,
            0x0007_0003,
            0x0007_00E8,
            0x0007_00FF,
            0x0007_0104,
            0x000C_00E9,
            0x0009_0001,
        ] {
            assert!(
                encode_macro_steps(1, &[Step::Key { usage, down: true }]).is_err(),
                "usage {usage:#x}"
            );
        }
        assert!(
            encode_macro_steps(
                1,
                &[Step::Button {
                    button: 5,
                    down: true
                }]
            )
            .is_ok()
        );
    }

    #[test]
    fn a_failed_read_back_leaves_the_slot_unknown() {
        let rev = "801301000000007f";
        let base = dump_map(LAYER0_DUMP);
        let before = page_hex(&base, 3);
        let mut changed = base;
        changed[60] = [0, 0, 0x73, 0];
        let after = page_hex(&changed, 3);
        let mut stored = Stored::new();
        stored.layers[0] = Some(base);
        // the SET goes out, then the read-back is unstable
        let mut l = link(&[rev, &before, &before, rev, &after, &before]);
        assert!(write_key_slot(&mut l, &mut stored, Layer::Base1, 60, [0, 0, 0x73, 0]).is_err());
        assert!(sent(&l).contains(&0x13));
        assert_eq!(
            stored.layers[0], None,
            "the old value must not look current"
        );
    }

    #[test]
    fn a_refused_key_write_touches_nothing() {
        let base = dump_map(LAYER0_DUMP);
        let mut stored = Stored::new();
        stored.layers[0] = Some(base);
        let mut l = link(&[]);
        // Fn (slot 65) bound to A: refused before the pre-read
        let err =
            write_key_slot(&mut l, &mut stored, Layer::Base1, 65, [0, 0, 0x04, 0]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(l.transport.log.is_empty());
        assert_eq!(stored.layers[0], Some(base), "the cache stays as it was");
    }

    #[test]
    fn keymap_writes_stay_on_the_user_layers() {
        let mut l = link(&[]);
        let refused = [
            packet(op::SET_KEY_SLOT, &[1, 60]), // a DKS/mod-tap layer
            encode_fn_slot(65, [0, 0, 0x04, 0]).unwrap(), // the Fn key in the Fn layer
            packet(op::SET_FN_SLOT, &[1, 60]),  // no second Fn layer
        ];
        for r in refused {
            assert_eq!(
                l.write(&r).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{:02x?}",
                &r[..3]
            );
        }
        assert!(l.transport.log.is_empty());
        assert!(
            l.write(&encode_key_slot(4, 60, [0, 0, 0x43, 0]).unwrap())
                .is_ok()
        );
        assert!(
            l.write(&encode_fn_slot(60, [0, 0, 0x43, 0]).unwrap())
                .is_ok()
        );
    }

    #[test]
    fn keymap_controls_show_loaded_layers_and_bound_macros() {
        let mut stored = Stored::new();
        let mut base = dump_map(LAYER0_DUMP);
        base[60] = [0x09, 1, 4, 0]; // F10 plays macro 5, toggle
        stored.layers[0] = Some(base);
        stored.macros[4] = Some(hex("010004b2043200000000").to_vec());
        let mut actions = Actions::default();
        let c = keymap_controls(&stored, &mut actions);
        let find = |id: &str| c.iter().find(|c| c.id == id).unwrap().kind.clone();
        let Kind::KeyMap {
            keys,
            actions: acts,
            options,
            max_keys,
        } = find("keymap_1")
        else {
            panic!()
        };
        assert_eq!((keys.len(), acts.len(), max_keys), (84, 84, 3));
        let f10 = keymap_keys().iter().position(|(_, s)| *s == 60).unwrap();
        assert_eq!(
            options[match &acts[f10] {
                Some(Action::Named(n)) => *n,
                a => panic!("{a:?}"),
            }],
            "Macro 5 (toggle)"
        );
        assert!(
            matches!(find("keymap_2"), Kind::KeyMap { actions, .. } if actions.iter().all(Option::is_none))
        );
        // #469: a layer the page hasn't shown can't be changed
        let on = |id: &str| {
            let c = c.iter().find(|c| c.id == id).unwrap();
            (c.enabled, c.unavailable.as_deref())
        };
        assert_eq!(on("keymap_1"), (true, None));
        assert_eq!(on("keymap_2"), (false, Some(LOADING)));
        let Kind::Macros { macros, .. } = find("macros") else {
            panic!()
        };
        assert!(macros[4].bound && !macros[3].bound);
        assert_eq!(macros[4].steps.as_ref().map(Vec::len), Some(4));
        assert_eq!(macros[0].steps, None, "not read yet");
        assert_eq!(
            find("keymap_state"),
            Kind::Readout("Loading: 1 of 6 layers, 1 of 50 macros".into())
        );
        let mut full = Stored::new();
        full.layers = [Some(base); 6];
        full.macros = vec![Some(vec![0; 256]); usize::from(MACRO_SLOTS)];
        let c = keymap_controls(&full, &mut actions);
        let state = &c.iter().find(|c| c.id == "keymap_state").unwrap().kind;
        assert_eq!(state, &Kind::Readout("Loaded".into()));
        let mut headings: Vec<_> = c.iter().map(|c| c.group.as_deref()).collect();
        headings.dedup();
        assert_eq!(headings, [Some("Keymap"), Some("Macros")]);
    }

    /// The two-page test macro for the live check: 15 × (A down 10 ms, A up 10 ms), repeat 1.
    fn live_macro() -> Vec<Step> {
        (0..15)
            .flat_map(|_| {
                [
                    Step::Key {
                        usage: 0x0007_0004,
                        down: true,
                    },
                    Step::Delay(10),
                    Step::Key {
                        usage: 0x0007_0004,
                        down: false,
                    },
                    Step::Delay(10),
                ]
            })
            .collect()
    }

    #[test]
    fn live_keymap_frames_are_the_reviewed_bytes() {
        let f24 = encode_key_slot(0, 60, [0, 0, 0x73, 0]).unwrap();
        assert_eq!(
            &f24[..12],
            &hex("1300 3c00 0000 00b0 0000 7300".replace(' ', "").as_str())[..12]
        );
        let mute = encode_fn_slot(60, [3, 0, 0xE2, 0]).unwrap();
        assert_eq!(
            &mute[..12],
            &hex("1500 3c00 0000 00ae 0300 e200".replace(' ', "").as_str())[..12]
        );
        let blob = encode_macro_steps(1, &live_macro()).unwrap();
        assert_eq!(blob.len(), 66, "two pages");
        let pages = encode_macro(49, &blob).unwrap();
        assert_eq!(pages.len(), 2);
        // the reviewed pages, all 64 bytes
        assert_eq!(
            &pages[0][..],
            &hex(
                "16310038000000800100048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a040a048a"
            )[..]
        );
        assert_eq!(
            &pages[1][..],
            &hex(
                "163101380100007e040a048a040a0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
            )[..]
        );
        let restore = encode_key_slot(0, 60, [0, 0, 0x43, 0]).unwrap();
        assert_eq!(&restore[..12], &hex("13003c00000000b000004300")[..12]);
        assert!(restore[12..].iter().all(|b| *b == 0));
        let fn_restore = encode_fn_slot(60, [3, 0, 0x23, 2]).unwrap();
        assert_eq!(&fn_restore[..12], &hex("15003c00000000ae03002302")[..12]);
        assert!(fn_restore[12..].iter().all(|b| *b == 0));
        let clear = encode_macro(49, &encode_macro_steps(0, &[]).unwrap()).unwrap();
        assert_eq!(clear.len(), 1);
        assert_eq!(&clear[0][..8], &hex("163100380100007f")[..8]);
        assert!(
            clear[0][8..].iter().all(|b| *b == 0),
            "the clear verified live in #11"
        );
    }

    /// Live keymap and macro writes, one step per run, named by `RGBGUI_AK820_STEP`:
    /// `remap` (layer 1 F10 → F24), `restore` (F10 back to F10), `fn_remap` (Fn layer F10 →
    /// Mute), `fn_restore` (back to WWW Home), `macro_write` (two pages into empty slot 50),
    /// `macro_clear` (slot 50 back to empty: decodes empty with bytes 0..=111 zero; 126/127 are
    /// the firmware's own). Every run first backs up layer 0, the Fn layer
    /// and macro slot 50 (raw pages, double-read) and compares them with the 2026-12-21 dumps.
    /// Forward steps need the starting value; the restores run from any other value, and the
    /// clear from any content while no layer binds slot 50. Each write is read back.
    /// Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_keymap_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_keymap_step",
        ) {
            return;
        }
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        let known = [
            "remap",
            "restore",
            "fn_remap",
            "fn_restore",
            "macro_write",
            "macro_clear",
        ];
        assert!(known.contains(&step.as_str()), "unknown step {step}"); // before opening anything
        let nodes: Vec<_> = hidraw::find(VID, PID)
            .into_iter()
            .filter(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| is_vendor_node(n.interface, &d))
            })
            .collect();
        assert_eq!(nodes.len(), 1, "exactly one vendor interface");
        let mut link = Link::new(
            Hidraw::open(&nodes[0]).unwrap(),
            SystemClock(Instant::now()),
        );
        eprintln!("firmware {}", identify(&mut link).unwrap());

        // backup: raw pages, double-read, saved before any write
        let mut pages = |op: u8, a: u8, n: u8| -> Vec<u8> {
            (0..n)
                .flat_map(|p| read_page(&mut link, op, a, p).expect("backup read failed: stop"))
                .collect()
        };
        let layer0 = pages(op::GET_KEYMATRIX, 0, 8);
        let layer4 = pages(op::GET_KEYMATRIX, 4, 8);
        let fn0 = pages(op::GET_FN, 0, 8);
        let macro50 = pages(op::GET_MACRO, 49, 4);
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let dir = backup_root().join(format!("ak820max-live-{secs}"));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in [
            ("layer0", &layer0),
            ("layer4", &layer4),
            ("fn0", &fn0),
            ("macro50", &macro50),
        ] {
            std::fs::write(dir.join(format!("{name}.bin")), bytes)
                .expect("backup write failed: stop");
        }
        eprintln!("backup in {}", dir.display());
        let differ = |name: &str, now: &[u8], dump: &str| {
            let old = dump_map(dump);
            let slots: Vec<usize> = (0..128)
                .filter(|&i| now[i * 4..i * 4 + 4] != old[i])
                .collect();
            eprintln!("{name}: slots differing from the 2026-12-21 dump: {slots:?}");
        };
        differ("layer 0", &layer0, LAYER0_DUMP);
        differ("Fn layer", &fn0, FN_DUMP);
        let slot60 = |bytes: &[u8]| -> [u8; 4] { bytes[240..244].try_into().unwrap() };

        let mut stored = Stored::new();
        let to_map = |bytes: &[u8]| -> Keymap {
            let mut m = [[0u8; 4]; 128];
            for (i, c) in bytes.chunks(4).enumerate() {
                m[i] = [c[0], c[1], c[2], c[3]];
            }
            m
        };
        let key_step =
            |layer: Layer, now: [u8; 4], from: Option<[u8; 4]>, to: [u8; 4]| (layer, now, from, to);
        let (layer, now, from, to) = match step.as_str() {
            "remap" => key_step(
                Layer::Base1,
                slot60(&layer0),
                Some([0, 0, 0x43, 0]),
                [0, 0, 0x73, 0],
            ),
            "restore" => key_step(Layer::Base1, slot60(&layer0), None, [0, 0, 0x43, 0]),
            "fn_remap" => key_step(
                Layer::Fn,
                slot60(&fn0),
                Some([3, 0, 0x23, 2]),
                [3, 0, 0xE2, 0],
            ),
            "fn_restore" => key_step(Layer::Fn, slot60(&fn0), None, [3, 0, 0x23, 2]),
            _ => {
                // macro steps
                let binds50 = |bytes: &[u8]| {
                    bytes
                        .chunks(4)
                        .any(|c| c[0] == 0x09 && c[2] == 49 && c[3] == 0)
                };
                let mut stored = Stored::new();
                if step == "macro_write" {
                    assert!(
                        macro50.iter().all(|b| *b == 0),
                        "slot 50 isn't empty: not writing"
                    );
                    let pages =
                        encode_macro(49, &encode_macro_steps(1, &live_macro()).unwrap()).unwrap();
                    eprintln!("SET {:02x?} / {:02x?}", &pages[0][..8], &pages[1][..8]);
                    write_macro(&mut link, &mut stored, 49, 1, &live_macro())
                        .expect("macro write failed: stop");
                    eprintln!(
                        "read back {:?}",
                        stored.macros[49]
                            .as_deref()
                            .and_then(decode_macro_steps)
                            .map(|(r, s)| (r, s.len()))
                    );
                } else {
                    assert!(
                        !binds50(&layer0) && !binds50(&layer4) && !binds50(&fn0),
                        "a layer binds slot 50: not clearing"
                    );
                    let clear = encode_macro(49, &[0u8; 6]).unwrap();
                    eprintln!("SET {:02x?}", &clear[0][..8]);
                    link.write(&clear[0]).expect("clear failed: stop");
                    let mut page0 =
                        read_page(&mut link, op::GET_MACRO, 49, 0).expect("read-back failed: stop");
                    eprintln!("page 0 after the clear: {:02x?}", &page0[48..64]);
                    if page0.iter().any(|b| *b != 0) {
                        // the old page-1 data (blob 56..) shows in GET page 0: clear both pages
                        let mut zero0 = packet(op::SET_MACRO, &[49, 0, 56, 0]);
                        let mut zero1 = packet(op::SET_MACRO, &[49, 1, 56, 1]);
                        assert_eq!(&zero0[..8], &hex("1631003800000080")[..8]);
                        assert_eq!(&zero1[..8], &hex("163101380100007e")[..8]);
                        zero0[8..].fill(0);
                        zero1[8..].fill(0);
                        eprintln!("two-page clear");
                        link.write(&zero0).expect("clear failed: stop");
                        link.write(&zero1).expect("clear failed: stop");
                        page0 = read_page(&mut link, op::GET_MACRO, 49, 0)
                            .expect("read-back failed: stop");
                    }
                    let page1 =
                        read_page(&mut link, op::GET_MACRO, 49, 1).expect("read-back failed: stop");
                    // cleared = decodes empty and blob bytes 0..=111 are zero; 126/127 (the end
                    // of GET page 1) are written by the firmware itself (#67) and not asserted
                    eprintln!("blob bytes 126/127: {:02x?}", &page1[62..64]);
                    let mut blob = page0.to_vec();
                    blob.extend_from_slice(&page1);
                    assert_eq!(
                        decode_macro_steps(&blob).map(|(_, s)| s.len()),
                        Some(0),
                        "slot 50 doesn't decode as empty"
                    );
                    assert!(
                        blob[..112].iter().all(|b| *b == 0),
                        "slot 50 bytes 0..=111 not zero after the clear"
                    );
                }
                return;
            }
        };
        if let Some(from) = from {
            assert_eq!(
                now, from,
                "{layer:?} slot 60 isn't as expected: not writing"
            );
        } else if now == to {
            eprintln!("{layer:?} slot 60 is already {to:02x?}: nothing to restore");
            return;
        }
        let map = to_map(if layer == Layer::Fn { &fn0 } else { &layer0 });
        stored.layers[layer.index()] = Some(map);
        eprintln!("SET {:02x?}", &layer.write(60, to).unwrap()[..12]);
        write_key_slot(&mut link, &mut stored, layer, 60, to)
            .expect("write failed or didn't land: stop");
        eprintln!(
            "read back {:02x?}",
            stored.layers[layer.index()].unwrap()[60]
        );
    }

    /// Live settings writes, one step per run, named by `RGBGUI_AK820_STEP`: `debounce` (1 → 2),
    /// `debounce_restore` (→ 1), `sleep` (Bluetooth light sleep 2 → 3 min), `sleep_restore`
    /// (→ 2 min), `layer2` (key layer 1 → 2), `layer1` (→ 1). Forward steps need the starting
    /// value; restores run from any other value. Each is read back. Runs only when
    /// `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_settings_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_settings_step",
        ) {
            return;
        }
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        type Start = Option<fn(&State) -> bool>;
        let (control, value, from): (&str, Value, Start) = match step.as_str() {
            "debounce" => ("debounce", Value::Number(2.0), Some(|s| s.debounce == 1)),
            "debounce_restore" => ("debounce", Value::Number(1.0), None),
            "sleep" => ("sleep_bt", Value::Number(3.0), Some(|s| s.sleep[0] == 120)),
            "sleep_restore" => ("sleep_bt", Value::Number(2.0), None),
            "layer2" => ("layer", Value::Index(1), Some(|s| s.profile == 0)),
            "layer1" => ("layer", Value::Index(0), None),
            other => panic!("unknown step {other}"), // before opening anything
        };
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        eprintln!(
            "before: debounce {} sleep {:?} layer {}",
            state.debounce, state.sleep, state.profile
        );
        if let Some(from) = from {
            assert!(
                from(&state),
                "not at the expected starting value: not writing"
            );
        } else if unchanged_setting(&state, control, &value) {
            eprintln!("already there: nothing to restore");
            return;
        }
        let report = encode_change(&state, &[], control, &value).unwrap();
        eprintln!("SET {:02x?}", &report[..16]);
        link.write(&report)
            .expect("SET failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read-back failed: stop");
        eprintln!(
            "after: debounce {} sleep {:?} layer {}",
            after.debounce, after.sleep, after.profile
        );
        assert!(
            unchanged_setting(&after, control, &value),
            "the keyboard didn't take it"
        );
        // nothing but the written field moved
        let mut rest = after.clone();
        match control {
            "debounce" => rest.debounce = state.debounce,
            "layer" => rest.profile = state.profile,
            _ => rest.sleep[0] = state.sleep[0], // the sleep steps write Bluetooth light sleep
        }
        assert_eq!(rest, state, "another setting moved");
    }

    #[test]
    fn live_settings_frames_are_the_reviewed_bytes() {
        let state = captured_state();
        let frame = |c: &str, v: Value| encode_change(&state, &[], c, &v).unwrap();
        assert_eq!(
            &frame("debounce", Value::Number(2.0))[..8],
            &hex("11000200000000ec")[..8]
        );
        assert_eq!(
            &frame("debounce", Value::Number(1.0))[..8],
            &hex("11000100000000ed")[..8]
        );
        let three = frame("sleep_bt", Value::Number(3.0));
        assert_eq!(&three[..16], &hex("12000000000000edb400780090069006")[..16]);
        let two = frame("sleep_bt", Value::Number(2.0));
        assert_eq!(&two[..16], &hex("12000000000000ed7800780090069006")[..16]);
        assert_eq!(
            &frame("layer", Value::Index(1))[..8],
            &hex("05040000000000f6")[..8]
        );
        assert_eq!(
            &frame("layer", Value::Index(0))[..8],
            &hex("05000000000000fa")[..8]
        );
        for f in [three, two] {
            assert!(f[16..].iter().all(|b| *b == 0));
        }
    }

    /// The part-2 live frames, each fully fixed (no fields carried from the board).
    fn part2_frame(step: &str) -> Option<Report> {
        let led = |mode, speed, flags, rgb| {
            encode_ledparam(&LedParam {
                mode,
                speed,
                brightness: 4,
                flags,
                rgb,
            })
        };
        let orange = [0xB4; 3];
        let cyan = [0x00, 0xC8, 0xC8];
        match step {
            "preset_sensitive" => encode_hall_preset(1),
            "preset_gaming" => encode_hall_preset(2),
            "preset_custom" => encode_hall_preset(3),
            "preset_comfort" => encode_hall_preset(0),
            "rt_on" => encode_hall_key(
                0,
                60,
                &HallKey {
                    mode: 0x80,
                    ..HALL_DEFAULT
                },
            ),
            "rt_off" => encode_hall_key(0, 60, &HALL_DEFAULT),
            // press at 1.0 mm, release at 0.5 mm: near the bottom only rapid trigger lets go
            "rt_shallow_off" | "rt_shallow_on" => encode_hall_key(
                0,
                60,
                &HallKey {
                    mode: if step == "rt_shallow_on" { 0x80 } else { 0 },
                    actuation: 9,
                    release: 4,
                    ..HALL_DEFAULT
                },
            ),
            "speed_fast" => led(0x13, 0, 0x01, orange),
            "speed_restore" => led(0x13, 2, 0x01, orange),
            "picture_mode" => led(0x0D, 2, 0x00, cyan),
            "picture_2" => led(0x0D, 2, 0x10, cyan),
            "picture_1" => led(0x0D, 2, 0x00, cyan),
            "lighting_restore" => led(0x13, 2, 0x01, orange),
            _ => None,
        }
    }

    #[test]
    fn part2_frames_are_the_reviewed_bytes() {
        let want = [
            ("preset_sensitive", "1d010000000000e1"),
            ("preset_gaming", "1d020000000000e0"),
            ("preset_custom", "1d030000000000df"),
            ("preset_comfort", "1d000000000000e2"),
            ("speed_fast", "071300040 1b4b4b4c4"),
            ("speed_restore", "0713020401b4b4b4c2"),
            ("picture_mode", "070d02040000c8c855"),
            ("picture_2", "070d02041000c8c845"),
            ("picture_1", "070d02040000c8c855"),
            ("lighting_restore", "0713020401b4b4b4c2"),
        ];
        for (step, bytes) in want {
            let bytes = bytes.replace(' ', "");
            let f = part2_frame(step).unwrap();
            assert_eq!(
                &f[..bytes.len() / 2],
                &hex(&bytes)[..bytes.len() / 2],
                "{step}"
            );
            assert!(
                f[bytes.len() / 2..].iter().all(|b| *b == 0),
                "{step} padding"
            );
        }
        let rt = part2_frame("rt_on").unwrap();
        assert_eq!(
            &rt[..26],
            &hex("1a000180 12003c16 1c020200 00000000 14000000 00000000 0024"
                .replace(' ', "")
                .as_str())[..26]
        );
        for (step, bytes) in [
            (
                "rt_shallow_off",
                "1a000100 09003c9f 04020200 00000000 14000000 00000000 0024",
            ),
            (
                "rt_shallow_on",
                "1a000180 09003c1f 04020200 00000000 14000000 00000000 0024",
            ),
        ] {
            let want = hex(&bytes.replace(' ', ""));
            assert_eq!(&part2_frame(step).unwrap()[..], &want[..], "{step}");
        }
        let off = part2_frame("rt_off").unwrap();
        assert_eq!(
            &off[..26],
            &hex("1a000100 12003c96 1c020200 00000000 14000000 00000000 0024"
                .replace(' ', "")
                .as_str())[..26]
        );
    }

    /// Live #45 part 2, one fixed frame per run, named by `RGBGUI_AK820_STEP` (see
    /// `part2_frame`). Presets and rapid trigger read 0x9D after; lighting steps read 0x87 and
    /// require the exact frame. Lighting steps need the state the previous step leaves; the
    /// restores (`preset_comfort`, `speed_restore`, `lighting_restore`) run from the effect they
    /// belong to. Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_part2_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_part2_step",
        ) {
            return;
        }
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        let frame = part2_frame(&step).unwrap_or_else(|| panic!("unknown step {step}")); // before opening
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        eprintln!(
            "before: led {:02x?} preset {} layer {}",
            state.led, state.hall_preset, state.profile
        );
        let mode19 = |m: u8| m == 0x13;
        let ok = match step.as_str() {
            s if s.starts_with("preset") || s.starts_with("rt") => state.profile == 0,
            "speed_fast" => {
                state.led
                    == LedParam {
                        mode: 0x13,
                        speed: 2,
                        brightness: 4,
                        flags: 1,
                        rgb: [0xB4; 3],
                    }
            }
            "speed_restore" => mode19(state.led.mode),
            "picture_mode" => mode19(state.led.mode) && state.led.speed == 2,
            "picture_2" | "picture_1" | "lighting_restore" => state.led.mode == 0x0D,
            _ => false,
        };
        assert!(ok, "not in the state this step expects: not writing");
        eprintln!(
            "SET {:02x?}",
            &frame[..if frame[0] == op::SET_HALL_KEY { 26 } else { 9 }]
        );
        link.write(&frame)
            .expect("SET failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read-back failed: stop");
        eprintln!("after: led {:02x?} preset {}", after.led, after.hall_preset);
        if frame[0] == op::SET_LEDPARAM {
            assert_eq!(
                encode_ledparam(&after.led).unwrap(),
                frame,
                "lighting read back differently"
            );
        } else if frame[0] == op::SET_HALL_PRESET {
            assert_eq!(after.hall_preset, frame[1], "preset read back differently");
        } else {
            assert_eq!(after.hall_preset, 3, "a switch record should select custom");
        }

        assert_eq!(
            (after.options, after.debounce, after.sleep),
            (state.options, state.debounce, state.sleep)
        );
        if after.led.mode == 0x0D {
            // what 0x8C reports under this picture: does each picture hold its own colours?
            let colors = read_picture(&mut link).expect("0x8C read failed");
            let sum: u64 = colors.iter().flatten().map(|b| u64::from(*b)).sum();
            let distinct: std::collections::BTreeSet<_> = colors.iter().collect();
            eprintln!(
                "0x8C picture {}: byte sum {sum}, {} distinct colours, keys 0..4 {:02x?}",
                (after.led.flags >> 4) + 1,
                distinct.len(),
                &colors[..4]
            );
        }
    }

    /// Live #42: sets the screen clock to the local time, once. The board can't report the
    /// time, so this checks the write is taken and nothing else moved; the screen shows the
    /// rest. Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_clock() {
        if !crate::devices::live_write_opt_in("devices::ajazz_ak820_max::tests::ak820_live_clock") {
            return;
        }
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        let (year, rest) = local_time().unwrap();
        let frame = encode_clock(year, rest).expect("local time out of range: not writing");
        eprintln!("SET {:02x?}", &frame[..15]);
        link.write(&frame)
            .expect("SET failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read-back failed: stop");
        assert_eq!(after, state, "the clock write moved another setting");
    }

    fn live_options<T: Transport, C: Clock>(link: &mut Link<T, C>) -> io::Result<[u8; 3]> {
        let r = get(link, op::GET_KBOPTION)?;
        Ok([r[2], r[3], r[4]])
    }

    fn options_frame(o: [u8; 3]) -> Report {
        packet(op::SET_KBOPTION, &[0, o[0], o[1], o[2]])
    }

    /// The probe proper: Win lock on, on layer 2, then layer 1's options read. Returns whether
    /// the layers share options, and layer 2's own options before the flip.
    fn layer2_probe<T: Transport, C: Clock>(
        link: &mut Link<T, C>,
        o1: [u8; 3],
        o2: &mut Option<[u8; 3]>,
    ) -> Result<bool, String> {
        let fail = |e: io::Error| e.to_string();
        let ensure = |ok: bool, what: String| if ok { Ok(()) } else { Err(what) };
        eprintln!("SET {:02x?}", &encode_layer(4).unwrap()[..8]);
        link.write(&encode_layer(4).unwrap()).map_err(fail)?;
        let layer = get(link, op::GET_PROFILE).map_err(fail)?[1];
        ensure(layer == 4, format!("0x85 reads {layer}, not 4"))?;
        let before = live_options(link).map_err(fail)?;
        eprintln!("layer 2 options: {before:02x?}");
        ensure(
            before[0] & OPT_KEYBOARD_LOCK == 0,
            "keyboard lock set on layer 2".into(),
        )?;
        *o2 = Some(before);
        let on = [before[0] | OPT_WIN_LOCK, before[1], before[2]];
        eprintln!("SET {:02x?}", &options_frame(on)[..8]);
        link.write(&options_frame(on)).map_err(fail)?;
        let read = live_options(link).map_err(fail)?;
        ensure(
            read == on,
            format!("layer 2 options read {read:02x?}, not {on:02x?}"),
        )?;
        eprintln!("SET {:02x?}", &encode_layer(0).unwrap()[..8]);
        link.write(&encode_layer(0).unwrap()).map_err(fail)?;
        let layer = get(link, op::GET_PROFILE).map_err(fail)?[1];
        ensure(layer == 0, format!("0x85 reads {layer}, not 0"))?;
        let l1 = live_options(link).map_err(fail)?;
        eprintln!("layer 1 options while layer 2 has Win lock on: {l1:02x?}");
        let shared = [o1[0] | OPT_WIN_LOCK, o1[1], o1[2]];
        ensure(
            l1 == o1 || l1 == shared,
            format!("layer 1 options read {l1:02x?}: neither"),
        )?;
        Ok(l1 == shared && shared != o1)
    }

    /// Back to the start: layer 2's options as they were (when known), then layer 1 with its own.
    fn layer2_restore<T: Transport, C: Clock>(
        link: &mut Link<T, C>,
        o1: [u8; 3],
        o2: Option<[u8; 3]>,
        shared: bool,
    ) {
        if let (Some(o2), false) = (o2, shared) {
            link.write(&encode_layer(4).unwrap())
                .expect("restore: layer 2");
            if live_options(link).expect("restore: read layer 2") != o2 {
                eprintln!("SET {:02x?}", &options_frame(o2)[..8]);
                link.write(&options_frame(o2))
                    .expect("restore: layer 2 options");
            }
            assert_eq!(
                live_options(link).unwrap(),
                o2,
                "layer 2 options not restored"
            );
        }
        link.write(&encode_layer(0).unwrap())
            .expect("restore: layer 1");
        if live_options(link).expect("restore: read layer 1") != o1 {
            eprintln!("SET {:02x?}", &options_frame(o1)[..8]);
            link.write(&options_frame(o1))
                .expect("restore: layer 1 options");
        }
    }

    /// Live #45: does key layer 2 keep its own backlight and Win-lock options? Turns Win lock on
    /// while on layer 2, reads layer 1's options, then restores both layers. Read back at every
    /// step; on any surprise it restores before failing. Runs only when `RGBGUI_LIVE_WRITE`
    /// names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_layer2_options() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_layer2_options",
        ) {
            return;
        }
        let mut link = live_link();
        let start = read_state(&mut link).unwrap();
        eprintln!(
            "start: layer {} options {:02x?}",
            start.profile, start.options
        );
        assert!(
            start.profile == 0 && start.options[0] & OPT_KEYBOARD_LOCK == 0,
            "needs layer 1 and no keyboard lock: not writing"
        );
        let o1 = start.options;
        let mut o2 = None;
        let outcome = layer2_probe(&mut link, o1, &mut o2);
        let shared = outcome.as_ref().is_ok_and(|s| *s);
        layer2_restore(&mut link, o1, o2, shared);
        let end = read_state(&mut link).expect("final read failed: stop");
        assert_eq!(end, start, "not back at the start");
        match outcome {
            Ok(true) => eprintln!("RESULT: layers 1 and 2 SHARE the options"),
            Ok(false) => eprintln!("RESULT: layer 2 keeps its OWN options"),
            Err(e) => panic!("probe stopped and restored: {e}"),
        }
    }

    /// The layer-2 probe and its restore on the simulated keyboard: the frames each outcome
    /// sends, and that a failure partway still turns Win lock off on both layers.
    #[test]
    fn the_layer2_probe_restores_whatever_happens() {
        let o1 = [0, 0, 0];
        let sets = |l: &Link<Fake, FakeClock>| -> Vec<Vec<u8>> {
            l.transport
                .frames
                .iter()
                .filter(|f| f[0] & 0x80 == 0)
                .map(|f| f[..3].to_vec())
                .collect()
        };
        let (to4, to0, on, off) = (vec![5, 4, 0], vec![5, 0, 0], vec![6, 0, 1], vec![6, 0, 0]);
        // per-layer: layer 1 still reads 00 while layer 2 has Win lock on
        let mut l = link(&[
            "8504", "86000000", "86000100", "8500", "86000000", "86000100", "86000000", "86000000",
        ]);
        let mut o2 = None;
        assert_eq!(layer2_probe(&mut l, o1, &mut o2), Ok(false));
        layer2_restore(&mut l, o1, o2, false);
        assert_eq!(
            sets(&l),
            [
                to4.clone(),
                on.clone(),
                to0.clone(),
                to4.clone(),
                off.clone(),
                to0.clone()
            ]
        );
        // shared: layer 1 reads Win lock on too; restored on layer 1 alone
        let mut l = link(&[
            "8504", "86000000", "86000100", "8500", "86000100", "86000100",
        ]);
        let mut o2 = None;
        assert_eq!(layer2_probe(&mut l, o1, &mut o2), Ok(true));
        layer2_restore(&mut l, o1, o2, true);
        assert_eq!(
            sets(&l),
            [
                to4.clone(),
                on.clone(),
                to0.clone(),
                to0.clone(),
                off.clone()
            ]
        );
        // the flip doesn't read back: stopped, and layer 2's options and layer 1 restored
        let mut l = link(&[
            "8504", "86000000", "86000000", "86000100", "86000000", "86000000",
        ]);
        let mut o2 = None;
        assert!(layer2_probe(&mut l, o1, &mut o2).is_err());
        layer2_restore(&mut l, o1, o2, false);
        assert_eq!(
            sets(&l),
            [
                to4.clone(),
                on.clone(),
                to4.clone(),
                off.clone(),
                to0.clone()
            ]
        );
        // the layer switch doesn't land: nothing flipped, back to layer 1, nothing else written
        let mut l = link(&["8500", "86000000"]);
        let mut o2 = None;
        assert!(layer2_probe(&mut l, o1, &mut o2).is_err() && o2.is_none());
        layer2_restore(&mut l, o1, o2, false);
        assert_eq!(sets(&l), [to4, to0]);
    }

    /// Four solid quadrants, easy to name by eye and showing the orientation: red top left,
    /// green top right, blue bottom left, white bottom right.
    fn corners() -> Vec<Rgb> {
        let half = SCREEN_SIDE / 2;
        (0..SCREEN_SIDE * SCREEN_SIDE)
            .map(|i| match (i % SCREEN_SIDE < half, i / SCREEN_SIDE < half) {
                (true, true) => [255, 0, 0],
                (false, true) => [0, 255, 0],
                (true, false) => [0, 0, 255],
                (false, false) => [255, 255, 255],
            })
            .collect()
    }

    #[test]
    fn the_corner_pattern_streams_column_by_column() {
        let (_, pages) = encode_still(0, &corners()).unwrap();
        let stream: Vec<u8> = pages
            .iter()
            .flat_map(|p| p[8..8 + usize::from(p[6])].to_vec())
            .collect();
        assert_eq!(stream.len(), FRAME_BYTES);
        let at = |x: usize, y: usize| {
            [
                stream[(x * SCREEN_SIDE + y) * 2],
                stream[(x * SCREEN_SIDE + y) * 2 + 1],
            ]
        };
        assert_eq!(
            (at(0, 0), at(127, 0), at(0, 127), at(127, 127)),
            ([0xF8, 0], [0x07, 0xE0], [0, 0x1F], [0xFF, 0xFF])
        );
    }

    /// Live #42: uploads the corner pattern as a still to stored picture
    /// `RGBGUI_AK820_PICTURE` (1..=5, as the vendor app numbers them), replacing what that slot
    /// holds for good: run it only for the slot the user agreed to give up. No default slot.
    /// Runs only when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "replaces a stored screen picture"]
    fn ak820_live_screen_still() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_screen_still",
        ) {
            return;
        }
        let picture: u8 = std::env::var("RGBGUI_AK820_PICTURE")
            .expect("set RGBGUI_AK820_PICTURE to the slot the user agreed to overwrite")
            .parse()
            .expect("a number 1..=5");
        assert!((1..=5).contains(&picture), "pictures are 1..=5");
        let (start, pages) = encode_still(picture - 1, &corners()).unwrap(); // before opening
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        eprintln!("announce {:02x?}", &start[..18]);
        link.upload_screen(&start, &pages)
            .expect("upload failed: stop, the endpoint may have stalled");
        let after = read_state(&mut link).expect("read-back failed: stop");
        assert_eq!(after, state, "the upload moved another setting");
        eprintln!(
            "uploaded picture {picture}: red top left, green top right, blue bottom left, white bottom right"
        );
    }

    /// Live #137: one key-mode step on the key named by `RGBGUI_AK820_KEY` (a slot), with
    /// `RGBGUI_AK820_STEP`:
    /// - `toggle_hold`, `toggle_dots`: the toggle record (layers 1..3 must be empty there)
    /// - `mod_tap`: the tap slot (layer 1) gets the key's layer-1 action, then the record
    /// - `hold_shift`: the key's layer-1 action (the mod-tap hold) becomes Left Shift
    /// - `hold_restore`: the layer-1 action back to `RGBGUI_AK820_HOLD` (hex, from the backup)
    /// - `dks`: the DKS record as the app enters it, with the seeded grid (action 1 held from
    ///   press past start to release past start); actions 2..4 must be empty
    /// - `dks_grid`: then the two-depth grid, action 1 tapped past the 0.7 mm start and again at
    ///   the bottom
    /// - `normal`: the tap slot emptied if it holds anything, then the normal record
    ///
    /// Needs layer 0 and the Custom preset; layers 0..3 are backed up before any binding write.
    /// The user's typing confirms the result. Restore the starting preset afterwards. Runs only
    /// when `RGBGUI_LIVE_WRITE` names this test.
    #[test]
    #[ignore = "writes to the keyboard"]
    fn ak820_live_key_mode_step() {
        if !crate::devices::live_write_opt_in(
            "devices::ajazz_ak820_max::tests::ak820_live_key_mode_step",
        ) {
            return;
        }
        let slot: u8 = std::env::var("RGBGUI_AK820_KEY")
            .expect("set RGBGUI_AK820_KEY to the slot the user chose")
            .parse()
            .expect("a slot number");
        assert!(
            KEYS.iter().any(|k| k.led_index == slot) && ![0, 65, 53].contains(&slot),
            "not a usable key"
        );
        let step = std::env::var("RGBGUI_AK820_STEP").expect("set RGBGUI_AK820_STEP");
        let record = |mode| {
            encode_hall_key(
                0,
                slot,
                &HallKey {
                    mode,
                    ..HALL_DEFAULT
                },
            )
            .expect("refused")
        };
        let mut link = live_link();
        let state = read_state(&mut link).unwrap();
        assert!(
            state.profile == 0 && state.hall_preset == CUSTOM_PRESET,
            "needs layer 1 and Custom: not writing"
        );
        let k = key_slots(&mut link, slot).unwrap();
        eprintln!("before: layers 0..3 at slot {slot}: {k:02x?}");
        assert!(
            k[2..].iter().all(|a| *a == [0; 4]),
            "layers 2..3 hold DKS bindings: not writing"
        );
        // every layer a step may touch, read in full and saved before the first binding write
        let mut stored = Stored::new();
        let dir = backup_root().join(format!("ak820max-live-modes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for layer in 0..=3u8 {
            let pages = read_pages(&mut link, op::GET_KEYMATRIX, layer, 0..KEYMAP_PAGES).unwrap();
            let map = decode_keymap(&pages).expect("a full layer");
            std::fs::write(
                dir.join(format!("layer{layer}.bin")),
                map.iter().flatten().copied().collect::<Vec<u8>>(),
            )
            .unwrap();
            match layer {
                0 => stored.layers[Layer::Base1.index()] = Some(map),
                1 => stored.layers[Layer::Tap1.index()] = Some(map),
                _ => {}
            }
        }
        eprintln!("backed up layers 0..3 to {}", dir.display());
        let hold = stored.layers[Layer::Base1.index()].unwrap()[usize::from(slot)];
        let mut bind = |layer, code: [u8; 4]| {
            eprintln!("SET {:02x?}", &layer_write(layer, slot, code)[..12]);
            write_key_slot(&mut link, &mut stored, layer, slot, code)
                .expect("binding write failed or didn't land: stop");
        };
        if ["toggle_hold", "toggle_dots", "mod_tap", "dks", "dks_grid"].contains(&step.as_str()) {
            assert!(
                !fn_action(k[0]),
                "the key's layer-1 action is Fn: not writing"
            );
        }
        let frame = match step.as_str() {
            "toggle_hold" | "toggle_dots" => {
                assert!(k[1] == [0; 4], "layer 1 holds a binding: not writing");
                Some(record(if step == "toggle_hold" { 0x04 } else { 0x05 }))
            }
            "mod_tap" => {
                assert!(k[1] == [0; 4], "layer 1 holds a binding: not writing");
                bind(Layer::Tap1, hold);
                Some(record(MOD_TAP))
            }
            "hold_shift" => {
                bind(Layer::Base1, [0, 0, 0xE1, 0]);
                None
            }
            "hold_restore" => {
                let code = std::env::var("RGBGUI_AK820_HOLD")
                    .expect("set RGBGUI_AK820_HOLD from the backup");
                let code = u32::from_str_radix(&code, 16).expect("hex").to_be_bytes();
                assert!(!fn_action(code), "RGBGUI_AK820_HOLD is Fn: not writing");
                bind(Layer::Base1, code);
                None
            }
            "dks" | "dks_grid" => {
                assert!(k[1] == [0; 4], "layer 1 holds a binding: not writing");
                let maps = if step == "dks" {
                    DKS_SEED
                } else {
                    [0x05, 0, 0, 0]
                };
                let key = HallKey {
                    mode: DKS,
                    dks_maps: maps,
                    ..HALL_DEFAULT
                };
                Some(encode_hall_key(0, slot, &key).expect("refused"))
            }
            "normal" => {
                if k[1] != [0; 4] {
                    bind(Layer::Tap1, [0; 4]);
                }
                Some(record(0x00))
            }
            other => panic!("unknown step {other}"),
        };
        if let Some(frame) = frame {
            eprintln!("SET {:02x?}", &frame[..26]);
            link.write(&frame)
                .expect("SET failed: stop, the endpoint may have stalled");
        }
        let after = read_state(&mut link).expect("read-back failed: stop");
        assert_eq!(after, state, "another setting moved");
        eprintln!(
            "after: layers 0..3 at slot {slot}: {:02x?}",
            key_slots(&mut link, slot).unwrap()
        );
        // hold = L, tap = L+1 (the spec's conflict 4; its body has them swapped): confirmed on
        // the board on 2026-12-22, a tap typed F10 and a hold gave Shift
        match step.as_str() {
            "dks" => eprintln!("expect: the key types once per press, like a normal key"),
            "dks_grid" => eprintln!(
                "expect: a light press (past 0.7 mm) types the key once, pressing to the bottom types it a second time"
            ),
            "mod_tap" => eprintln!(
                "expect: a tap and a hold both type the key, as before (both slots hold its own action)"
            ),
            "hold_shift" => eprintln!(
                "expect: a tap types the key, holding it with another key gives Shift+that key"
            ),
            _ => {}
        }
    }

    fn layer_write(layer: Layer, slot: u8, code: [u8; 4]) -> Report {
        layer.write(slot, code).expect("refused")
    }
}

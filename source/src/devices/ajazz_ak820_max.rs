//! AJAZZ AK820 MAX (sold as Epomaker x AJAZZ), ROYUAN yc500 firmware on USB 3151:4015.
//!
//! The protocol is 64-byte feature reports, report ID 0, on the vendor interface (usage page
//! 0xFFFF, usage 2, USB interface 2). See the research dossier on issue #11.
//! These are plain packet encoders and decoders; the transport comes with #3.

pub const VID: u16 = 0x3151;
pub const PID: u16 = 0x4015;
/// Reply to identify (0x8F) that names this board; 3151:4015 alone is shared by 90+ boards.
pub const DEVICE_ID: u32 = 1694;
pub const REPORT_LEN: usize = 64;

pub type Report = [u8; REPORT_LEN];

pub mod op {
    pub const SET_LEDPARAM: u8 = 0x07;
    pub const SET_USERPIC: u8 = 0x0C;
    pub const GET_REV: u8 = 0x80;
    pub const GET_PROFILE: u8 = 0x85;
    pub const GET_KBOPTION: u8 = 0x86;
    pub const GET_LEDPARAM: u8 = 0x87;
    pub const GET_KEYMATRIX: u8 = 0x89;
    pub const GET_FN: u8 = 0x90;
    pub const GET_DEBOUNCE: u8 = 0x91;
    pub const GET_SLEEP: u8 = 0x92;
    pub const GET_AUTO_OS: u8 = 0x97;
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

/// Backlight state. `speed` is the wire value (yc500: 1 fastest .. 5 slowest).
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
    if p.mode > MAX_MODE || !(1..=5).contains(&p.speed) || p.brightness > 4 {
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

/// 128 slots × 4 bytes, read as 8 raw pages with `packet(GET_KEYMATRIX | GET_FN, &[profile, page])`.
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

pub const USERPIC_BYTES: usize = 128 * 3;
const USERPIC_PAGE: usize = 56;

/// Per-key colours (RGB per slot, slot = LED index) as 7 SET_USERPIC pages; mode 13 shows them.
/// shortcut: writes flash and stalls the endpoint if repeated fast; rate-limit in the driver.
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

/// One key cap for the per-key widget. x/y/w/h in key units (1.0 = one key), x/y top-left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Key {
    pub label: &'static str,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Matrix slot `column * 6 + row`: the USERPIC colour index and the keymap slot.
    pub led_index: u8,
}

const fn k(label: &'static str, x: f32, y: f32, w: f32, led_index: u8) -> Key {
    Key {
        label,
        x,
        y,
        w,
        h: 1.0,
        led_index,
    }
}

/// 75% ANSI, 81 keys; slots read from this board's keymap. The knob (press = slot 53, turns =
/// slots 90/91) has no LED and is not listed.
/// shortcut: F-row gaps and the knob/screen area are a generic 75% guess, not measured.
pub const KEYS: &[Key] = &[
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
    k("`", 0.0, 1.0, 1.0, 1),
    k("1", 1.0, 1.0, 1.0, 7),
    k("2", 2.0, 1.0, 1.0, 13),
    k("3", 3.0, 1.0, 1.0, 19),
    k("4", 4.0, 1.0, 1.0, 25),
    k("5", 5.0, 1.0, 1.0, 31),
    k("6", 6.0, 1.0, 1.0, 37),
    k("7", 7.0, 1.0, 1.0, 43),
    k("8", 8.0, 1.0, 1.0, 49),
    k("9", 9.0, 1.0, 1.0, 55),
    k("0", 10.0, 1.0, 1.0, 61),
    k("-", 11.0, 1.0, 1.0, 67),
    k("=", 12.0, 1.0, 1.0, 73),
    k("Backspace", 13.0, 1.0, 2.0, 79),
    k("Del", 15.0, 1.0, 1.0, 85),
    k("Tab", 0.0, 2.0, 1.5, 2),
    k("Q", 1.5, 2.0, 1.0, 8),
    k("W", 2.5, 2.0, 1.0, 14),
    k("E", 3.5, 2.0, 1.0, 20),
    k("R", 4.5, 2.0, 1.0, 26),
    k("T", 5.5, 2.0, 1.0, 32),
    k("Y", 6.5, 2.0, 1.0, 38),
    k("U", 7.5, 2.0, 1.0, 44),
    k("I", 8.5, 2.0, 1.0, 50),
    k("O", 9.5, 2.0, 1.0, 56),
    k("P", 10.5, 2.0, 1.0, 62),
    k("[", 11.5, 2.0, 1.0, 68),
    k("]", 12.5, 2.0, 1.0, 74),
    k("\\", 13.5, 2.0, 1.5, 80),
    k("PgUp", 15.0, 2.0, 1.0, 86),
    k("Caps", 0.0, 3.0, 1.75, 3),
    k("A", 1.75, 3.0, 1.0, 9),
    k("S", 2.75, 3.0, 1.0, 15),
    k("D", 3.75, 3.0, 1.0, 21),
    k("F", 4.75, 3.0, 1.0, 27),
    k("G", 5.75, 3.0, 1.0, 33),
    k("H", 6.75, 3.0, 1.0, 39),
    k("J", 7.75, 3.0, 1.0, 45),
    k("K", 8.75, 3.0, 1.0, 51),
    k("L", 9.75, 3.0, 1.0, 57),
    k(";", 10.75, 3.0, 1.0, 63),
    k("'", 11.75, 3.0, 1.0, 69),
    k("Enter", 12.75, 3.0, 2.25, 81),
    k("PgDn", 15.0, 3.0, 1.0, 87),
    k("Shift", 0.0, 4.0, 2.25, 4),
    k("Z", 2.25, 4.0, 1.0, 16),
    k("X", 3.25, 4.0, 1.0, 22),
    k("C", 4.25, 4.0, 1.0, 28),
    k("V", 5.25, 4.0, 1.0, 34),
    k("B", 6.25, 4.0, 1.0, 40),
    k("N", 7.25, 4.0, 1.0, 46),
    k("M", 8.25, 4.0, 1.0, 52),
    k(",", 9.25, 4.0, 1.0, 58),
    k(".", 10.25, 4.0, 1.0, 64),
    k("/", 11.25, 4.0, 1.0, 70),
    k("Shift", 12.25, 4.0, 1.75, 76),
    k("Up", 14.0, 4.0, 1.0, 82),
    k("End", 15.0, 4.0, 1.0, 88),
    k("Ctrl", 0.0, 5.0, 1.25, 5),
    k("Win", 1.25, 5.0, 1.25, 17),
    k("Alt", 2.5, 5.0, 1.25, 23),
    k("Space", 3.75, 5.0, 6.25, 41),
    k("Alt", 10.0, 5.0, 1.0, 59),
    k("Fn", 11.0, 5.0, 1.0, 65),
    k("Ctrl", 12.0, 5.0, 1.0, 71),
    k("Left", 13.0, 5.0, 1.0, 77),
    k("Down", 14.0, 5.0, 1.0, 83),
    k("Right", 15.0, 5.0, 1.0, 89),
];

#[cfg(test)]
mod tests {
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
            LedParam { speed: 0, ..ok },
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
}

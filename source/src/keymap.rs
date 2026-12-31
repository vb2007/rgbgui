//! Key-map editing helpers for the glue: how actions read as text, and back.

use crate::Usage;
use rgbgui::model::{self, Action};
use slint::SharedString;

/// Separates the keys of a chord in text. Spaces around it keep names that end in "+"
/// ("Vol +") readable and parseable.
const JOIN: &str = " + ";

/// A key's action as it shows on the key: an option's name, a chord, or "—" when unknown.
pub fn action_text(action: Option<&Action>, options: &[String]) -> String {
    match action {
        None => "—".into(),
        Some(Action::Named(i)) => options.get(*i).cloned().unwrap_or_else(|| "—".into()),
        Some(Action::Keys(usages)) => chord_text(usages),
    }
}

/// "L Ctrl + C"; a usage without a short name shows as "0x00070073".
pub fn chord_text(usages: &[u32]) -> String {
    let name = |u: &u32| model::usage_name(*u).map_or_else(|| format!("{u:#010x}"), str::to_string);
    usages.iter().map(name).collect::<Vec<_>>().join(JOIN)
}

/// The action that `text` names: an option, by its exact name, or a chord of usage names (or
/// "0x00070073" for a usage without one) joined with " + ", of at most `max_keys` usages a key
/// map accepts. Options win when a text is both: an option and a chord of the same name do the
/// same thing on the devices that have both.
pub fn parse_action(text: &str, options: &[String], max_keys: usize) -> Option<Action> {
    let text = text.trim();
    if text.is_empty() {
        return None; // not an option without a name
    }
    if let Some(i) = options.iter().position(|o| o == text) {
        return Some(Action::Named(i));
    }
    let usages = parse_chord(text)?;
    let repeated = usages
        .iter()
        .enumerate()
        .any(|(i, u)| usages[..i].contains(u));
    ((1..=max_keys).contains(&usages.len())
        && !repeated
        && usages.iter().all(|u| model::valid_usage(*u)))
    .then_some(Action::Keys(usages))
}

/// Splits a chord's text into usages, taking the longest known name at each step, since some
/// names contain " + " themselves ("Vol +" followed by " + C" reads "Vol + + C").
fn parse_chord(text: &str) -> Option<Vec<u32>> {
    let mut usages = Vec::new();
    let mut rest = text;
    loop {
        let (usage, len) = model::USAGES
            .iter()
            .filter(|(_, n)| {
                rest.starts_with(n) && (rest.len() == n.len() || rest[n.len()..].starts_with(JOIN))
            })
            .max_by_key(|(_, n)| n.len())
            .map(|(u, n)| (*u, n.len()))
            .or_else(|| {
                let token = rest.split(JOIN).next()?;
                let hex = token.strip_prefix("0x")?;
                // from_str_radix takes a sign; a usage is plain hex digits
                if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                let usage = u32::from_str_radix(hex, 16).ok()?;
                Some((usage, token.len()))
            })?;
        usages.push(usage);
        rest = &rest[len..];
        if rest.is_empty() {
            return Some(usages);
        }
        rest = rest.strip_prefix(JOIN)?;
    }
}

/// `chord` with `usage` added at the end, unless it's already in it or the chord is full.
pub fn chord_add(chord: &[i32], usage: i32, max_keys: i32) -> Vec<i32> {
    let mut keys = chord.to_vec();
    if !keys.contains(&usage) && (keys.len() as i32) < max_keys {
        keys.push(usage);
    }
    keys
}

/// `chord` without its last usage.
pub fn chord_pop(chord: &[i32]) -> Vec<i32> {
    chord[..chord.len().saturating_sub(1)].to_vec()
}

/// What else somebody types to find an item: the full name where it's cut short to fit on a key
/// cap (#858), and other usual words (#968). Items of the chord picker, then of the key maps and
/// the mouse's buttons; one that both have stands here once.
///
/// The key maps don't list keys, and say where those are when a search finds nothing (#781): no
/// word of theirs may be one that somebody types to find a key.
#[rustfmt::skip]
const WORDS: &[(&str, &[&str])] = &[
    ("Bksp", &["backspace"]),
    ("Esc", &["escape"]),
    ("Enter", &["return"]),
    ("Space", &["spacebar"]),
    ("Caps", &["caps lock"]),
    ("PrtSc", &["print screen", "screenshot"]),
    ("ScrLk", &["scroll lock"]),
    ("NumLk", &["num lock"]),
    ("Pause", &["break"]),
    ("Ins", &["insert"]),
    ("Del", &["delete"]),
    ("PgUp", &["page up"]),
    ("PgDn", &["page down"]),
    ("Up", &["up arrow", "arrow up"]),
    ("Down", &["down arrow", "arrow down"]),
    ("Left", &["left arrow", "arrow left"]),
    ("Right", &["right arrow", "arrow right"]),
    ("Menu", &["context menu"]),
    ("-", &["minus", "hyphen", "dash"]),
    ("=", &["equals"]),
    ("[", &["open bracket"]),
    ("]", &["close bracket"]),
    ("\\", &["backslash"]),
    ("Non-US #", &["hash"]),
    (";", &["semicolon"]),
    ("'", &["apostrophe", "quote"]),
    ("`", &["backtick", "grave"]),
    (",", &["comma"]),
    (".", &["period", "dot", "full stop"]),
    ("/", &["slash"]),
    ("Non-US \\", &["backslash"]),
    ("KP /", &["numpad slash", "divide"]),
    ("KP *", &["numpad asterisk", "multiply"]),
    ("KP -", &["numpad minus", "subtract"]),
    ("KP +", &["numpad plus", "add"]),
    ("KP .", &["numpad dot", "decimal"]),
    ("L Ctrl", &["left control"]),
    ("R Ctrl", &["right control"]),
    ("L Win", &["left windows", "left super", "left meta"]),
    ("R Win", &["right windows", "right super", "right meta"]),
    // "alt" is L Alt's too, or R Alt would come first: Enter takes the left key
    ("L Alt", &["alt"]),
    ("R Alt", &["alt gr", "altgr"]),
    ("Bright +", &["brightness up", "brighter"]),
    ("Bright -", &["brightness down", "darker"]),
    ("Next", &["next track", "next song"]),
    ("Prev", &["previous track", "previous song"]),
    ("Stop", &["stop media"]),
    ("Play", &["play/pause", "play pause"]),
    ("Vol +", &["volume up", "louder"]),
    ("Vol -", &["volume down", "quieter"]),
    ("Media", &["media player", "music"]),
    ("Mail", &["email", "e-mail"]),
    ("Calc", &["calculator"]),
    ("Files", &["file manager", "explorer"]),
    ("Search", &["find"]),
    ("Web", &["browser", "web browser", "home page", "internet"]),
    ("Back", &["browser back"]),
    ("Forward", &["browser forward"]),
    // key maps
    ("Disabled", &["nothing", "no action"]),
    ("Base layer", &["default"]),
    ("The key's own function", &["default", "normal"]),
    ("The button's own function", &["default", "normal", "factory"]),
    ("Mouse left", &["left click", "left button"]),
    ("Mouse right", &["right click", "right button"]),
    ("Mouse middle", &["middle click", "middle button", "wheel click"]),
    ("Mouse back", &["back button"]),
    ("Mouse forward", &["forward button"]),
    ("Wheel up", &["scroll up"]),
    ("Wheel down", &["scroll down"]),
    ("Power", &["shut down", "shutdown", "turn off"]),
    ("Sleep", &["suspend", "standby"]),
    ("Screen: time or animation", &["display", "clock"]),
    ("Backlight on/off", &["lighting", "light on"]),
    // the mouse's buttons
    ("Left click", &["mouse left", "left button"]),
    ("Right click", &["mouse right", "right button"]),
    ("Middle click", &["mouse middle", "middle button", "wheel click"]),
    ("Wheel tilt left", &["scroll left"]),
    ("Wheel tilt right", &["scroll right"]),
    ("Scroll up", &["wheel up"]),
    ("Scroll down", &["wheel down"]),
    ("DPI up", &["sensitivity up", "faster"]),
    ("DPI down", &["sensitivity down", "slower"]),
    ("DPI cycle", &["cycle dpi", "sensitivity cycle"]),
    ("DPI default", &["default dpi"]),
    ("DPI shift", &["sniper"]),
    ("Cycle profile", &["switch profile"]),
    ("G-Shift", &["gshift", "g shift"]),
    ("Volume up", &["louder"]),
    ("Volume down", &["quieter"]),
    ("Play/pause", &["play pause"]),
    ("Next track", &["next song"]),
    ("Previous track", &["previous song"]),
    ("Escape", &["esc"]),
    ("Browser home", &["home page"]),
    ("Browser refresh", &["reload"]),
    ("Stop media", &["stop music"]),
    ("Web browser", &["internet"]),
    ("File manager", &["explorer", "files"]),
    ("Email", &["e-mail"]),
    ("Brightness up", &["brighter"]),
    ("Brightness down", &["darker"]),
    ("Alt+Tab", &["alt tab", "switch window"]),
    ("Print Screen", &["screenshot"]),
];

/// The start of a name, and what it's short for.
const LONG_STARTS: &[(&str, &str)] = &[("L ", "left "), ("R ", "right "), ("KP ", "numpad ")];

/// What an item is found by besides its name, in lower case.
fn words(item: &str) -> impl Iterator<Item = String> {
    let start = |(short, long): &(&str, &str)| Some(format!("{long}{}", item.strip_prefix(short)?));
    let own = WORDS.iter().filter(move |(name, _)| *name == item);
    own.flat_map(|(_, words)| words.iter().map(|w| w.to_string()))
        .chain(LONG_STARTS.iter().find_map(start))
        .map(|name| name.to_lowercase())
}

/// The indices of `items` that contain `query` in their name, or in `words` from the start of a
/// word ("end" isn't "suspend", #976), ignoring case; all of them for an empty query. An exact
/// match comes first, then those that start with the query, then those where a word does: Enter
/// takes the first one, and "up" is also in "PgUp" (#888), "own" in "DPI down" (#1205). Of two
/// equal ones the name goes before the word: the mouse has "Browser back" and "Back". An item
/// without a name can't be picked here, and is left out.
pub fn filter(items: &[SharedString], query: &str) -> Vec<i32> {
    let query = query.trim().to_lowercase();
    let rank = |name: String| match name.find(&query)? {
        0 if name == query => Some(0),
        0 => Some(1),
        // not only after a space: "Alt+Tab"
        _ if name
            .match_indices(&query)
            .any(|(i, _)| !name[..i].ends_with(char::is_alphanumeric)) =>
        {
            Some(2)
        }
        _ => Some(3),
    };
    let best = |item: &SharedString| {
        let name = rank(item.to_lowercase()).map(|r| (r, false));
        let word = words(item)
            .filter(|w| w.starts_with(&query) || w.contains(&format!(" {query}")))
            .filter_map(rank)
            .min()
            .map(|r| (r, true));
        name.into_iter().chain(word).min()
    };
    let mut found: Vec<((i32, bool), i32)> = (items.iter().zip(0..))
        .filter(|(item, _)| !item.is_empty())
        .filter_map(|(item, i)| Some((best(item)?, i)))
        .collect();
    found.sort();
    found.into_iter().map(|(_, i)| i).collect()
}

/// The usages a chord may use, for the chord picker.
pub fn usages() -> Vec<Usage> {
    model::USAGES
        .iter()
        .filter(|(u, _)| model::valid_usage(*u))
        .map(|(u, name)| Usage {
            code: *u as i32,
            name: (*name).into(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Vec<String> {
        ["Default", "Vol +", "Macro 1"].map(String::from).to_vec()
    }

    #[test]
    fn actions_read_as_names_chords_or_unknown() {
        assert_eq!(action_text(Some(&Action::Named(1)), &opts()), "Vol +");
        assert_eq!(action_text(None, &opts()), "—");
        assert_eq!(
            action_text(Some(&Action::Keys(vec![0x0007_00E0, 0x0007_0006])), &opts()),
            "L Ctrl + C"
        );
    }

    #[test]
    fn text_parses_back_to_the_same_action() {
        let ctrl_c = Action::Keys(vec![0x0007_00E0, 0x0007_0006]);
        assert_eq!(parse_action("Vol +", &opts(), 3), Some(Action::Named(1)));
        assert_eq!(
            parse_action(&action_text(Some(&ctrl_c), &opts()), &opts(), 3),
            Some(ctrl_c)
        );
        assert_eq!(
            parse_action("L Ctrl + L Shift + L Alt + C", &opts(), 3),
            None,
            "over max_keys"
        );
        assert_eq!(parse_action("Nope", &opts(), 3), None);
    }

    #[test]
    fn chords_with_plus_names_and_hex_usages_round_trip() {
        for usages in [
            vec![0x000C_00E9, 0x0007_0006],              // "Vol +" first, then "C"
            vec![0x0007_00E0, 0x0007_0057, 0x0007_0006], // "KP +" in the middle
            vec![0x0007_0073],                           // no short name: shown and parsed as hex
        ] {
            let text = chord_text(&usages);
            assert_eq!(parse_chord(&text), Some(usages), "{text}");
        }
        assert_eq!(parse_chord("C + Nope"), None);
        assert_eq!(parse_chord("C +"), None);
        assert_eq!(parse_chord("0x+70004"), None, "signed hex");
        assert_eq!(parse_action("C + C", &opts(), 3), None, "a key twice");
    }

    #[test]
    fn chord_add_skips_duplicates_and_stops_when_full_and_pop_drops_the_last() {
        let c = chord_add(&[], 1, 2);
        let c = chord_add(&c, 1, 2);
        assert_eq!(c, vec![1], "no duplicate");
        let c = chord_add(&c, 2, 2);
        assert_eq!(chord_add(&c, 3, 2), vec![1, 2], "full at max");
        assert_eq!(chord_pop(&c), vec![1]);
        assert_eq!(chord_pop(&[]), Vec::<i32>::new());
    }

    #[test]
    fn filter_ignores_case_and_keeps_order() {
        let items: Vec<SharedString> = ["Default", "Vol +", "Vol -", "Macro 1"]
            .map(Into::into)
            .to_vec();
        assert_eq!(filter(&items, "vol"), vec![1, 2]);
        assert_eq!(filter(&items, ""), vec![0, 1, 2, 3]);
        assert_eq!(filter(&["A", "", "B"].map(Into::into), ""), vec![0, 2]);
    }

    /// #858: the page's key picture says "Backspace" and "Left Ctrl".
    #[test]
    fn filter_finds_keys_by_their_full_names() {
        let names: Vec<SharedString> = usages().into_iter().map(|u| u.name).collect();
        let found = |query: &str| {
            let found = filter(&names, query);
            found
                .iter()
                .map(|&i| names[i as usize].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(found("Backspace"), ["Bksp"]);
        assert_eq!(found("bksp"), ["Bksp"]);
        assert_eq!(found("left ctrl"), ["L Ctrl"]);
        assert_eq!(found("right alt"), ["R Alt"]);
        assert_eq!(found("numpad 5"), ["KP 5"]);
        // the arrow key comes with the modifiers on that side
        assert_eq!(
            found("left"),
            ["Left", "L Ctrl", "L Shift", "L Alt", "L Win"]
        );
        // the name as typed comes first, also where it's part of another key's name (#888)
        for name in &names {
            assert_eq!(found(name)[0], name.as_str());
            for word in words(name).filter(|w| w != "backslash") {
                assert_eq!(found(&word)[0], name.as_str(), "{word}");
            }
        }
        assert_eq!(found("space"), ["Space"]);
        assert_eq!(found("cap")[0], "Caps", "not Esc, from \"escape\"");
        for (start, _) in LONG_STARTS {
            assert!(names.iter().any(|n| n.starts_with(start)), "{start}");
        }
    }

    /// The lists somebody searches: the chord picker's, the key maps' of the AK820 (with the
    /// board's own functions) and the mouse buttons'.
    fn searched() -> [Vec<SharedString>; 3] {
        use rgbgui::devices::{ajazz_ak820_max as ak820, g502};
        let mut actions = ak820::Actions::default();
        actions.decode([0x0A, 0x09, 0x00, 0x00], ak820::Layer::Fn, 22);
        actions.decode([0x0A, 0x21, 0x00, 0x00], ak820::Layer::Fn, 40);
        let layers = [ak820::Layer::Base1, ak820::Layer::Fn];
        [
            usages().into_iter().map(|u| u.name).collect(),
            layers
                .iter()
                .flat_map(|l| actions.options(*l))
                .map(Into::into)
                .collect(),
            g502::actions_names().into_iter().map(Into::into).collect(),
        ]
    }

    /// #968: what somebody types who hasn't seen the list.
    #[test]
    fn filter_finds_items_by_the_words_one_types() {
        let [keys, map, buttons] = searched();
        let found = |items: &[SharedString], query: &str| -> Vec<String> {
            let found = filter(items, query);
            found
                .iter()
                .map(|&i| items[i as usize].to_string())
                .collect()
        };
        for (query, names) in [
            ("volume", &["Vol +", "Vol -"][..]),
            ("super", &["L Win", "R Win"]),
            ("windows", &["L Win", "R Win"]),
            ("control", &["L Ctrl", "R Ctrl"]),
            ("alt", &["L Alt", "R Alt"]),
            ("arrow", &["Right", "Left", "Down", "Up"]),
            ("browser", &["Web", "Back", "Forward"]),
            ("calculator", &["Calc"]),
            ("previous track", &["Prev"]),
            ("screenshot", &["PrtSc"]),
            ("bracket", &["[", "]"]),
            ("pause", &["Pause", "Play"]),
        ] {
            assert_eq!(found(&keys, query), names, "{query}");
        }
        for (query, first) in [
            ("left click", "Mouse left"),
            ("scroll up", "Wheel up"),
            ("suspend", "Sleep"),
        ] {
            assert_eq!(found(&map, query)[0], first, "{query}");
        }
        // keys aren't in the key maps: only an empty list says where they are (#781)
        for key in [
            "super",
            "windows",
            "volume",
            "mute",
            "backspace",
            "browser",
            "arrow",
        ] {
            assert_eq!(found(&map, key), [""; 0], "{key}");
        }
        // nor is any other name or word of a key, but for those that the mouse's buttons and wheel
        // have in their names, and single characters
        let by_name = ["left", "right", "up", "down", "back", "forward"];
        for key in &keys {
            for query in words(key).chain([key.to_lowercase()]) {
                if query.len() > 1 && !by_name.contains(&query.as_str()) {
                    assert_eq!(found(&map, &query), [""; 0], "{query}");
                }
            }
        }
        for (query, first) in [
            ("wheel up", "Scroll up"),
            ("sensitivity", "DPI up"),
            ("sniper", "DPI shift"),
            ("louder", "Volume up"),
            ("screenshot", "Print Screen"),
            ("mouse left", "Left click"),
            // the start of a word goes before the middle of one ("DPI down", "New tab")
            ("own", "The button's own function"),
            ("tab", "Alt+Tab"),
        ] {
            assert_eq!(found(&buttons, query)[0], first, "{query}");
        }
        // a name as typed still comes first, whatever words the others have
        for items in [&keys, &map, &buttons] {
            for name in items.iter().filter(|n| !n.is_empty()) {
                assert_eq!(found(items, name)[0], name.as_str());
            }
        }
        // a renamed item would lose its words
        let mut seen = std::collections::HashSet::new();
        for (name, words) in WORDS {
            assert!(seen.insert(name), "{name} stands there twice");
            let lists = [&keys, &map, &buttons];
            assert!(lists.iter().any(|l| l.iter().any(|n| n == name)), "{name}");
            assert!(words.iter().all(|w| *w == w.to_lowercase()), "{name}");
        }
    }

    #[test]
    fn the_usages_offered_are_exactly_the_valid_ones() {
        let all = usages();
        let valid = model::USAGES
            .iter()
            .filter(|(u, _)| model::valid_usage(*u))
            .count();
        assert_eq!(all.len(), valid);
        assert!(all.iter().all(|u| model::valid_usage(u.code as u32)));
        // one of each page is offered
        assert!(
            all.iter()
                .any(|u| u.code as u32 == 0x0007_00E0 && u.name == "L Ctrl")
        );
        assert!(all.iter().any(|u| u.code as u32 >> 16 == 0x0C));
    }
}

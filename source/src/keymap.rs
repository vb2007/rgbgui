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

/// The full names of keys whose name is cut short to fit on a key cap.
const LONG_NAMES: &[(&str, &str)] = &[
    ("Bksp", "backspace"),
    ("Esc", "escape"),
    ("Caps", "caps lock"),
    ("PrtSc", "print screen"),
    ("ScrLk", "scroll lock"),
    ("NumLk", "num lock"),
    ("Ins", "insert"),
    ("Del", "delete"),
    ("PgUp", "page up"),
    ("PgDn", "page down"),
];

/// The start of a name, and what it's short for.
const LONG_STARTS: &[(&str, &str)] = &[("L ", "left "), ("R ", "right "), ("KP ", "numpad ")];

/// The full name, in lower case, of an item whose name is cut short (#858).
fn long_name(item: &str) -> Option<String> {
    let whole = LONG_NAMES.iter().find(|(short, _)| *short == item);
    let start = |(short, long): &(&str, &str)| Some(format!("{long}{}", item.strip_prefix(short)?));
    whole
        .map(|(_, long)| long.to_string())
        .or_else(|| LONG_STARTS.iter().find_map(start))
        .map(|name| name.to_lowercase())
}

/// The indices of `items` that contain `query` in their name or full name, ignoring case; all
/// of them for an empty query. An exact name comes first, then those that start with the query:
/// Enter takes the first one, and "space" is also in "backspace" (#888).
pub fn filter(items: &[SharedString], query: &str) -> Vec<i32> {
    let query = query.trim().to_lowercase();
    let rank = |name: String| match name.find(&query)? {
        0 if name == query => Some(0),
        0 => Some(1),
        _ => Some(2),
    };
    let best = |item: &SharedString| {
        let long = long_name(item).and_then(rank);
        rank(item.to_lowercase()).into_iter().chain(long).min()
    };
    let mut found: Vec<(i32, i32)> = (items.iter().zip(0..))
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
            if let Some(long) = long_name(name) {
                assert_eq!(found(&long)[0], name.as_str(), "{long}");
            }
        }
        assert_eq!(found("space"), ["Space", "Bksp"]);
        assert_eq!(found("cap")[0], "Caps", "not Esc, from \"escape\"");
        // a renamed key would lose its full name
        for (short, _) in LONG_NAMES {
            assert!(names.iter().any(|n| n == short), "{short}");
        }
        for (start, _) in LONG_STARTS {
            assert!(names.iter().any(|n| n.starts_with(start)), "{start}");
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

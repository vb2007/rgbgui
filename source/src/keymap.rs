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

/// The action that `text` names: an option, by its exact name, or a chord of usage names
/// joined with " + ", of at most `max_keys` usages a key map accepts.
pub fn parse_action(text: &str, options: &[String], max_keys: usize) -> Option<Action> {
    let text = text.trim();
    if let Some(i) = options.iter().position(|o| o == text) {
        return Some(Action::Named(i));
    }
    let usages = text
        .split(JOIN)
        .map(|name| {
            let name = name.trim();
            model::USAGES
                .iter()
                .find(|(_, n)| *n == name)
                .map(|(u, _)| *u)
        })
        .collect::<Option<Vec<_>>>()?;
    ((1..=max_keys).contains(&usages.len()) && usages.iter().all(|u| model::valid_usage(*u)))
        .then_some(Action::Keys(usages))
}

/// The indices of `items` that contain `query`, ignoring case; all of them for an empty query.
pub fn filter(items: &[SharedString], query: &str) -> Vec<i32> {
    let query = query.trim().to_lowercase();
    (0..items.len())
        .filter(|&i| items[i].to_lowercase().contains(&query))
        .map(|i| i as i32)
        .collect()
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
    fn filter_ignores_case_and_keeps_order() {
        let items: Vec<SharedString> = ["Default", "Vol +", "Vol -", "Macro 1"]
            .map(Into::into)
            .to_vec();
        assert_eq!(filter(&items, "vol"), vec![1, 2]);
        assert_eq!(filter(&items, ""), vec![0, 1, 2, 3]);
    }

    #[test]
    fn every_usage_offered_is_one_a_key_map_accepts() {
        let all = usages();
        assert!(!all.is_empty());
        assert!(all.iter().all(|u| model::valid_usage(u.code as u32)));
    }
}

//! Screen readers on Linux hear every value (#151). AT-SPI, through AccessKit, drops a string
//! `accessible-value` (only numbers arrive), but descriptions arrive. So every element in
//! `ui/**/*.slint` that sets `accessible-value` also sets `accessible-description`: the value
//! itself when it's text, or its unit (or "") when it's a bare number. Whether a value is a
//! number isn't known statically, so the rule asks it of every one.

use std::path::Path;

/// `src` with comments and string contents turned into spaces (newlines kept), so braces and
/// names inside them don't count. Handles `\{ ... }` interpolation, with strings inside it.
fn code_only(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        i = match (b[i], b.get(i + 1)) {
            (b'/', Some(b'/')) => blank(&mut out, i, find(b, i, b"\n")),
            (b'/', Some(b'*')) => blank(&mut out, i, find(b, i + 2, b"*/") + 2),
            (b'"', _) => string(b, &mut out, i),
            _ => i + 1,
        };
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find(b: &[u8], from: usize, what: &[u8]) -> usize {
    (from..b.len())
        .find(|&j| b[j..].starts_with(what))
        .unwrap_or(b.len())
}

fn blank(out: &mut [u8], from: usize, to: usize) -> usize {
    let to = to.min(out.len());
    out[from..to]
        .iter_mut()
        .filter(|c| **c != b'\n')
        .for_each(|c| *c = b' ');
    to
}

/// Blanks the string starting at `start` (its opening quote) and returns the index after it.
fn string(b: &[u8], out: &mut [u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' if b.get(i + 1) == Some(&b'{') => {
                // interpolation: code up to the matching brace, strings in it included
                let mut depth = 0;
                i += 1;
                while i < b.len() {
                    match b[i] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        b'"' => {
                            i = string(b, out, i);
                            continue;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i += 1;
            }
            b'\\' => i += 2,
            b'"' => return blank(out, start, i + 1),
            _ => i += 1,
        }
    }
    blank(out, start, b.len())
}

/// Byte offsets of each `name:` binding (not `name-more:` nor `xname:`).
fn bindings<'a>(code: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    code.match_indices(name).map(|(i, _)| i).filter(move |&i| {
        let before = code[..i].chars().next_back();
        let after = code[i + name.len()..].trim_start();
        !before.is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_')
            && after.starts_with(':')
    })
}

/// The element (brace block) around `at`: from its `{` to its `}`.
fn element(code: &str, at: usize) -> (usize, usize) {
    let b = code.as_bytes();
    let mut depth = 0;
    let open = (0..at)
        .rev()
        .find(|&j| {
            match b[j] {
                b'}' => depth += 1,
                b'{' if depth == 0 => return true,
                b'{' => depth -= 1,
                _ => {}
            }
            false
        })
        .unwrap_or(0);
    let mut depth = 0;
    let close = (open..b.len())
        .find(|&j| {
            match b[j] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            depth == 0
        })
        .unwrap_or(b.len());
    (open, close)
}

/// The element's own text: its body without the bodies of the elements inside it.
fn own(code: &str, (open, close): (usize, usize)) -> String {
    let mut depth = 0;
    code[open..close]
        .chars()
        .filter(|&c| {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            depth == 1 && c != '{'
        })
        .collect()
}

/// Line numbers of each `has` whose element doesn't set `needs` too.
fn without(src: &str, has: &str, needs: &str) -> Vec<usize> {
    let code = code_only(src);
    bindings(&code, has)
        .filter(|&at| {
            let body = own(&code, element(&code, at));
            bindings(&body, needs).next().is_none()
        })
        .map(|at| code[..at].lines().count())
        .collect()
}

fn slint_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            slint_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "slint") {
            out.push(path);
        }
    }
}

/// Every `has` in `ui/` stands beside a `needs`; the scan has to find `least` of them.
fn check(has: &str, needs: &str, least: usize, why: &str) {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    slint_files(&ui, &mut files);
    let (mut found, mut missing) = (0, Vec::new());
    for file in files {
        let src = std::fs::read_to_string(&file).unwrap();
        found += bindings(&code_only(&src), has).count();
        for line in without(&src, has, needs) {
            missing.push(format!(
                "{}:{line}",
                file.strip_prefix(&ui).unwrap().display()
            ));
        }
    }
    assert!(found >= least, "the scan found only {found} of {has}");
    assert!(
        missing.is_empty(),
        "{has} without {needs} ({why}): {missing:?}"
    );
}

#[test]
fn every_accessible_value_has_a_description() {
    check(
        "accessible-value",
        "accessible-description",
        7,
        "AT-SPI drops string values, #151",
    );
}

#[test]
fn every_selected_item_is_selectable() {
    check(
        "accessible-item-selected",
        "accessible-item-selectable",
        5,
        "Slint passes the selection on only then, #632",
    );
}

#[test]
fn the_scan_sees_elements_comments_and_strings() {
    let src = r#"
A {
    accessible-value: "x"; // accessible-description: "not code"
    accessible-action-set-value(v) => {}
    B { accessible-description: "a child's"; }
}
C {
    accessible-value: "\{a ? "}" : "{"}";
    D { accessible-value: 1; }
    accessible-description: "after a child";
}
E { accessible-value-minimum: 0; text: "accessible-value: 1"; }
/* F { accessible-value: 2; } */
"#;
    let found = without(src, "accessible-value", "accessible-description");
    assert_eq!(found, [3, 9]);
}

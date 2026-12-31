//! Every piece of text in the UI stays readable (#201): nothing is cut off unless the whole
//! text can still be read somewhere. This scans `ui/**/*.slint` for the shapes that cut text:
//!
//! - `elide`: a Text with `overflow: elide` (or `TextOverflow.elide`).
//! - `fixed-width`: a Text with a fixed width and no wrap, which clips with no ellipsis.
//! - `no-wrap`: a Text with no wrap whose text is data or a long sentence. It widens the page,
//!   or runs past a popup's edge, instead of wrapping.
//! - `fixed-height`: a wrapping Text with a fixed height (px, phx, rem, ...), or inside a box
//!   of one, which cuts its last lines.
//! - `combo-box`: a std ComboBox outside `widgets/fit-combobox.slint`. Its list is only as wide
//!   as the closed box, and elides longer options.
//! - `field-width`: a LineEdit with a px width: its placeholder doesn't grow with the font.
//! - `button`: a Button whose caption is data or longer than 24 characters. Buttons neither
//!   wrap nor elide.
//! - `scroll-height`: a scroll view whose content layout doesn't set
//!   `min-height: self.preferred-height`. A scroll view lays its content out at the min height,
//!   where Slint 1.19 measures a wrapped Text too short and cuts its last lines.
//! - `scroll-width`: a wrapping Text of data, with no width bound, in a component placed in a
//!   scroll view of the same file. Its longest word sets its min width, and a scroll view grows
//!   past its own width with that, which cuts off every row (#322): give it `min-width: 0`.
//!
//! A component that inherits Text, directly or through another, is a Text at each use, with
//! its definition's bindings. Enum values count with or without their type (`TextWrap.no-wrap`).
//!
//! Text that has to be cut anyway goes in `ALLOWED`, with where its whole text can be read.
//! An entry that matches nothing fails too, so the list stays true.

use std::path::Path;

/// (file under ui/, rule, the element's text, model or placeholder, why it may stay as it is)
const ALLOWED: &[(&str, &str, &str, &str)] = &[
    (
        "app-window.slint",
        "elide",
        "device.detail",
        "the sidebar id: the device page's subtitle shows it whole, and so do the item's \
         tooltip and accessible description",
    ),
    (
        "edge.slint",
        "scroll-height",
        "ScrollView",
        "the bar under a page that is too wide: a view without any content (#1094)",
    ),
    (
        "widgets/keyboard.slint",
        "elide",
        "k.label",
        "a key cap is as wide as the key: the line under the keyboard names the hovered or \
         cursor key in full, and so does the key's accessible label",
    ),
    (
        "widgets/keyboard.slint",
        "elide",
        "root.cap(k)",
        "a key cap is as wide as the key: the line under the keyboard shows the hovered or \
         cursor key's value in full, and so does the key's accessible description",
    ),
    (
        "widgets/keyboard.slint",
        "scroll-height",
        "ScrollView",
        "the keyboard picture: its keys have set heights and no wrapped text (#376)",
    ),
    (
        "widgets/search-list.slint",
        "elide",
        "root.items[idx]",
        "key and action names, the longest about 150 px in a list at least 280 px wide; each \
         row's accessible label has the whole name",
    ),
    (
        "widgets/fit-combobox.slint",
        "no-wrap",
        "o",
        "measures the widest option on one line; hidden",
    ),
    (
        "widgets/fit-combobox.slint",
        "elide",
        "option",
        "an open list's row: FitComboBox is as wide as its widest option plus its arrow, so it \
         never elides; the row's accessible label has the whole option",
    ),
    (
        "widgets/number-box.slint",
        "no-wrap",
        "root.minimum",
        "measures the lower limit on one line; hidden",
    ),
    (
        "widgets/number-box.slint",
        "no-wrap",
        "root.maximum",
        "measures the upper limit on one line; hidden",
    ),
    (
        "controls.slint",
        "button",
        "control.running ? \"Working…\" : control.text == \"\" ? control.label : control.text",
        "an action's caption: glue.rs drops the note in brackets from a long name (caption), \
         and the label column beside it shows the whole name",
    ),
    (
        "controls.slint",
        "button",
        "action.text",
        "the confirm button repeats the action button's caption (glue.rs caption); the label \
         column beside the action shows the whole name",
    ),
    (
        "widgets/macro-editor.slint",
        "button",
        "Backend.chord-text([root.step.usage]) + \"  ▾\"",
        "the button is as wide as its caption (the key column floors at its min width, at \
         least 140 px); the longest is a key's number, \"0x00070087\", and when the row wouldn't fit \
         the 636 px editor of a 960 px window, Press/Release moves under the key (#246)",
    ),
    (
        "widgets/keyboard.slint",
        "button",
        "\"Apply to selected \" + root.noun + \"s\"",
        "\"keys\" or \"buttons\": 25 characters at most, which fit the page of a 960 px window \
         at twice the usual font",
    ),
    (
        "widgets/strip.slint",
        "button",
        "step < 0 ? \"−\" + (-step) : \"+\" + step",
        "−10, −1, +1 or +10",
    ),
];

#[test]
fn ui_text_is_never_cut_off() {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    collect(&ui, &mut files);
    assert!(
        files.len() > 10,
        "found the .slint files in {}",
        ui.display()
    );
    let sources: Vec<(String, String)> = files
        .iter()
        .map(|path| {
            let rel = path.strip_prefix(&ui).unwrap().to_string_lossy();
            (
                rel.replace('\\', "/"),
                std::fs::read_to_string(path).unwrap(),
            )
        })
        .collect();
    // components inheriting Text, from every file: a use can be in another file
    let texts = text_components(&sources.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>());
    let mut found = Vec::new();
    for (rel, src) in &sources {
        found.extend(scan(rel, src, &texts));
    }
    let allowed = |f: &Found| {
        ALLOWED
            .iter()
            .any(|(file, rule, what, _)| f.file == *file && f.rule == *rule && f.what == *what)
    };
    let mut problems: Vec<String> = found
        .iter()
        .filter(|f| !allowed(f))
        .map(|f| format!("ui/{}:{}: {}: {}", f.file, f.line, f.rule, f.what))
        .collect();
    for (file, rule, what, _) in ALLOWED {
        if !found
            .iter()
            .any(|f| f.file == *file && f.rule == *rule && f.what == *what)
        {
            problems.push(format!(
                "ALLOWED has ({file}, {rule}, {what}), which matches nothing: remove it"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "text that can be cut off (#201):\n  {}\n\
         Wrap it (wrap: word-wrap) or give it room. Text that has to stay cut goes in ALLOWED \
         in this file, with where the whole text can be read.",
        problems.join("\n  ")
    );
}

/// The scanner itself: each rule fires on a snippet, so the guard can't quietly stop working.
#[test]
fn scanner_catches_each_rule() {
    let cases = [
        ("Text { text: name; overflow: elide; }", "elide"),
        (
            "Text { text: t; wrap: word-wrap; overflow: TextOverflow.elide; }",
            "elide",
        ),
        (
            "component CutLabel inherits Text { overflow: elide; } \
             component T inherits Rectangle { CutLabel { width: 80px; text: \"a\"; } }",
            "elide",
        ),
        (
            "component Base inherits Text { } component Cap inherits Base { width: 80px; } \
             component T inherits Rectangle { if a: Cap { text: \"a\"; } }",
            "fixed-width",
        ),
        ("Text { width: 80px; text: \"a\"; }", "fixed-width"),
        (
            "Text { width: Theme.label-width; text: \"a\"; }",
            "fixed-width",
        ),
        ("Text { text: device.name; }", "no-wrap"),
        (
            "Text { text: device.name; wrap: TextWrap.no-wrap; }",
            "no-wrap",
        ),
        (
            "Text { text: \"A sentence long enough to widen a page\"; }",
            "no-wrap",
        ),
        (
            "Rectangle { height: 58px; VerticalLayout { Text { text: n; wrap: word-wrap; } } }",
            "fixed-height",
        ),
        (
            "Rectangle { height: 2rem; Text { text: n; wrap: word-wrap; } }",
            "fixed-height",
        ),
        (
            "Rectangle { height: 40phx; Text { text: n; wrap: word-wrap; } }",
            "fixed-height",
        ),
        (
            "Text { text: n; wrap: word-wrap; height: 1.2rem; }",
            "fixed-height",
        ),
        (
            "component Note inherits Text { wrap: word-wrap; height: 20px; } \
             component T inherits Rectangle { Note { text: n; } }",
            "fixed-height",
        ),
        ("if a: ComboBox { model: m; }", "combo-box"),
        (
            "f := LineEdit { width: 240px; placeholder-text: \"x\"; }",
            "field-width",
        ),
        ("Button { text: control.label; }", "button"),
        (
            "ScrollView { VerticalLayout { Text { text: t; wrap: word-wrap; } } }",
            "scroll-height",
        ),
        (
            "component Row inherits Rectangle { HorizontalLayout { \
             Text { text: d.name; wrap: word-wrap; } } } \
             component T inherits Rectangle { ScrollPane { VerticalLayout { \
             min-height: self.preferred-height; for d in ds: Row { } } } }",
            "scroll-width",
        ),
    ];
    for (src, rule) in cases {
        let found = scan_snippet(src);
        assert!(
            found.iter().any(|f| f.rule == rule),
            "{rule} on `{src}`: {found:?}"
        );
    }
    // and stays quiet on the shapes that keep text whole
    let fine = [
        "ScrollView { VerticalLayout { min-height: self.preferred-height; alignment: start; } }",
        "ScrollView { @children }",
        "Text { text: device.name; wrap: word-wrap; }",
        "Text { text: a ? \"Short\" : \"Also short\"; }",
        "Text { width: 180px; text: label; wrap: word-wrap; }",
        "Rectangle { min-height: 58px; Text { text: n; wrap: word-wrap; } }",
        "Rectangle { height: 20px; Text { text: \"—\"; } }",
        "Button { text: \"Save\"; }",
        "TextInput { text: t; }",
        "// Text { text: commented; overflow: elide; }",
        "Text { text: \"a; b { c\"; wrap: word-wrap; }",
        "Text { text: device.name; wrap: TextWrap.word-wrap; }",
        "Rectangle { min-height: 2rem; Text { text: n; wrap: word-wrap; } }",
        "component Row inherits Rectangle { \
         Text { text: d.name; wrap: word-wrap; min-width: 0; } \
         Text { text: d.tip; wrap: word-wrap; max-width: 28rem; } } \
         component T inherits Rectangle { ScrollPane { VerticalLayout { \
         min-height: self.preferred-height; for d in ds: Row { } } } }",
        "component Body inherits Text { wrap: word-wrap; } \
         component T inherits Rectangle { Body { text: device.name; } }",
    ];
    for src in fine {
        let found = scan_snippet(src);
        assert!(found.is_empty(), "nothing on `{src}`: {found:?}");
    }
}

/// `src` scanned as a file: whole when it defines its own components, else as the body of one.
fn scan_snippet(src: &str) -> Vec<Found> {
    let src = if src.starts_with("component ") {
        src.to_string()
    } else {
        format!("component T inherits Rectangle {{ {src} }}")
    };
    scan("t.slint", &src, &text_components(&[&src]))
}

#[derive(Debug)]
struct Found {
    file: String,
    line: usize,
    rule: &'static str,
    what: String,
}

fn collect(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|e| e == "slint") {
            out.push(p);
        }
    }
}

fn scan(file: &str, src: &str, texts: &[TextComponent]) -> Vec<Found> {
    let masked = mask(src);
    let m = masked.as_bytes();
    let line = |at: usize| src[..at].matches('\n').count() + 1;
    let mut found = Vec::new();
    let mut wrapping_texts = Vec::new(); // start offsets of Texts that wrap
    let mut unbounded = Vec::new(); // those of data with no width bound: (offset, text)
    let mut scrolls = Vec::new(); // each scroll view's `{` and `}`
    for (name, start, open) in elements(m, texts) {
        let close = matching(m, open);
        let mut props = properties(src, m, open, close);
        // a use of a component that inherits Text: its definition's bindings, then the use's
        let name = match texts.iter().find(|(n, _)| n == name) {
            Some((_, base)) => {
                props = merged(base, props);
                "Text"
            }
            None => name,
        };
        let prop = |k: &str| props.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        let text = prop("text").unwrap_or("");
        let has_text = !text.is_empty();
        let mut hit = |rule, what: &str| {
            found.push(Found {
                file: file.into(),
                line: line(start),
                rule,
                what: what.into(),
            })
        };
        match name {
            "Text" => {
                let wraps = prop("wrap").is_some_and(|w| !has_word(w, "no-wrap"));
                if wraps {
                    wrapping_texts.push(start);
                    let bounds = ["width", "min-width", "max-width"];
                    if !short_literal(text, 20) && bounds.iter().all(|b| prop(b).is_none()) {
                        unbounded.push((start, text.to_string()));
                    }
                }
                if prop("overflow").is_some_and(|o| has_word(o, "elide")) {
                    hit("elide", text);
                } else if !wraps && prop("width").is_some_and(|w| !w.ends_with('%')) {
                    hit("fixed-width", text);
                } else if !wraps && has_text && !short_literal(text, 20) {
                    hit("no-wrap", text);
                }
                // its own fixed height cuts its last lines, as a box's does (below)
                if let Some(h) = prop("height").filter(|h| wraps && fixed_length(h)) {
                    hit("fixed-height", &format!("height: {h}"));
                }
            }
            "ComboBox" if file != "widgets/fit-combobox.slint" => {
                hit("combo-box", prop("model").unwrap_or(""))
            }
            "LineEdit" if prop("width").is_some_and(|w| w.contains("px")) => {
                hit("field-width", prop("placeholder-text").unwrap_or(""))
            }
            "Button" if has_text && !short_literal(text, 24) => hit("button", text),
            // the first child: the content, unless the scroll view only forwards @children
            "ScrollView" | "ScrollPane" if !masked[open..close].contains("@children") => {
                let child = elements_any(&m[..close], open + 1).next();
                let ok = child.is_some_and(|(_, child_open)| {
                    let props = properties(src, m, child_open, matching(m, child_open));
                    props
                        .iter()
                        .any(|(n, v)| n == "min-height" && v == "self.preferred-height")
                });
                if !ok {
                    hit("scroll-height", name);
                }
            }
            _ => {}
        }
        if matches!(name, "ScrollView" | "ScrollPane") {
            scrolls.push((open, close));
        }
    }
    // the components of this file that a scroll view holds, and their unbounded Texts
    for at in words(m, "component") {
        let name = masked[at + "component".len()..].split_whitespace().next();
        let held = scrolls.iter().any(|&(open, close)| {
            elements_any(&m[..close], open + 1).any(|(start, _)| {
                let end = (start..close).find(|&i| !is_ident(m[i])).unwrap_or(close);
                Some(&masked[start..end]) == name
            })
        });
        let Some(open) = masked[at..].find('{').map(|i| at + i).filter(|_| held) else {
            continue;
        };
        let close = matching(m, open);
        for (start, text) in unbounded.iter().filter(|(t, _)| *t > open && *t < close) {
            found.push(Found {
                file: file.into(),
                line: line(*start),
                rule: "scroll-width",
                what: text.clone(),
            });
        }
    }
    // a fixed `height` on a block that holds a wrapping Text
    for at in words(m, "height") {
        let rest = &masked[at + "height".len()..];
        let Some(value) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let value = value[..value.find(';').unwrap_or(0)].trim();
        if !fixed_length(value) {
            continue;
        }
        let open = enclosing(m, at);
        let close = matching(m, open);
        if wrapping_texts.iter().any(|&t| t > open && t < close) {
            found.push(Found {
                file: file.into(),
                line: line(at),
                rule: "fixed-height",
                what: format!("height: {value}"),
            });
        }
    }
    found
}

/// A length that doesn't grow with a text's lines: a number of px, phx, rem, pt, mm, cm or in.
fn fixed_length(v: &str) -> bool {
    ["px", "phx", "rem", "pt", "mm", "cm", "in"]
        .iter()
        .any(|unit| {
            v.strip_suffix(unit)
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
        })
}

/// Whether `word` is one of the identifiers in `expr`: `elide` in `TextOverflow.elide`.
fn has_word(expr: &str, word: &str) -> bool {
    expr.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|w| w == word)
}

/// A component that inherits Text, directly or through another one: its name, and the
/// bindings its definitions set, which a use overrides.
type TextComponent = (String, Vec<(String, String)>);

/// Every `component Name inherits Text { .. }` in `srcs`, and every component that inherits
/// one of those, in any order and any file.
fn text_components(srcs: &[&str]) -> Vec<TextComponent> {
    let mut out: Vec<TextComponent> = Vec::new();
    loop {
        let known = out.len();
        for src in srcs {
            let masked = mask(src);
            let m = masked.as_bytes();
            for at in words(m, "component") {
                let Some(open) = masked[at..].find('{').map(|i| at + i) else {
                    continue;
                };
                // `component Name inherits Base {`
                let head: Vec<&str> = masked[at..open].split_whitespace().collect();
                let [_, name, "inherits", base] = head[..] else {
                    continue;
                };
                if out.iter().any(|(n, _)| n == name) {
                    continue;
                }
                let base = match base {
                    "Text" => Vec::new(),
                    _ => match out.iter().find(|(n, _)| n == base) {
                        Some((_, props)) => props.clone(),
                        None => continue,
                    },
                };
                let own = properties(src, m, open, matching(m, open));
                out.push((name.to_string(), merged(&base, own)));
            }
        }
        if out.len() == known {
            return out;
        }
    }
}

/// `base`'s bindings that `own` doesn't set, then `own`'s.
fn merged(base: &[(String, String)], own: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<_> = base
        .iter()
        .filter(|(n, _)| !own.iter().any(|(o, _)| o == n))
        .cloned()
        .collect();
    out.extend(own);
    out
}

/// The source with comments and string contents blanked, byte for byte, so braces and `;` in
/// them don't count and offsets stay the same.
fn mask(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                out[i] = b' ';
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            let end = src[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
            for o in &mut out[i..end] {
                if *o != b'\n' {
                    *o = b' ';
                }
            }
            i = end;
        } else if b[i] == b'"' {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                let n = if b[i] == b'\\' { 2 } else { 1 };
                for o in out.iter_mut().skip(i).take(n) {
                    *o = b'_';
                }
                i += n;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    // only ASCII bytes replaced whole characters' bytes, so this is still UTF-8
    String::from_utf8(out).unwrap()
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// Offsets of `word` as a whole identifier.
fn words<'a>(m: &'a [u8], word: &'a str) -> impl Iterator<Item = usize> + 'a {
    (0..m.len().saturating_sub(word.len() - 1)).filter(move |&i| {
        m[i..].starts_with(word.as_bytes())
            && (i == 0 || !is_ident(m[i - 1]))
            && m.get(i + word.len()).is_none_or(|&c| !is_ident(c))
    })
}

/// Each element instance of the kinds the rules look at, and of the components that inherit
/// Text: (name, offset, offset of its `{`).
fn elements<'a>(m: &[u8], texts: &'a [TextComponent]) -> Vec<(&'a str, usize, usize)> {
    let mut out = Vec::new();
    // ScrollPane: #189's wrapper around a ScrollView
    let kinds = [
        "Text",
        "ComboBox",
        "LineEdit",
        "Button",
        "ScrollView",
        "ScrollPane",
    ];
    for name in kinds
        .into_iter()
        .chain(texts.iter().map(|(n, _)| n.as_str()))
    {
        for at in words(m, name) {
            let after = at + name.len();
            let Some(open) = (after..m.len()).find(|&i| !m[i].is_ascii_whitespace()) else {
                continue;
            };
            let before = (0..at).rev().find(|&i| !m[i].is_ascii_whitespace());
            // `Text {`, `if c: Text {`, `for x in y: Text {`, `id := Text {`
            let placed = match before {
                None => true,
                Some(p) => matches!(m[p], b'{' | b'}' | b';' | b':' | b'='),
            };
            if m[open] == b'{' && placed {
                out.push((name, at, open));
            }
        }
    }
    out
}

/// The elements after `from`, in order, whatever their name: (offset of the name, of its `{`).
fn elements_any(m: &[u8], from: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
    (from..m.len()).filter_map(move |open| {
        if m[open] != b'{' {
            return None;
        }
        let end = (from..open).rev().find(|&i| !m[i].is_ascii_whitespace())? + 1;
        let start = (from..end).rev().take_while(|&i| is_ident(m[i])).last()?;
        m[start].is_ascii_uppercase().then_some((start, open))
    })
}

fn matching(m: &[u8], open: usize) -> usize {
    let mut depth = 0;
    for (i, &c) in m.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    m.len()
}

/// The `{` of the block around `at`.
fn enclosing(m: &[u8], at: usize) -> usize {
    let mut depth = 0;
    for i in (0..at).rev() {
        match m[i] {
            b'}' => depth += 1,
            b'{' if depth == 0 => return i,
            b'{' => depth -= 1,
            _ => {}
        }
    }
    0
}

/// The block's own `name: value;` bindings, not its children's, with values from the source.
fn properties(src: &str, m: &[u8], open: usize, close: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut piece = open + 1;
    for i in open + 1..close {
        match m[i] {
            b'{' => {
                depth += 1;
                piece = usize::MAX;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    piece = i + 1;
                }
            }
            b';' if depth == 0 && piece != usize::MAX => {
                let part = &m[piece..i];
                // `name: value`, not `id := Element` or `<=>`
                if let Some(c) = part.iter().position(|&c| c == b':')
                    && part.get(c + 1) != Some(&b'=')
                {
                    let name = String::from_utf8_lossy(&part[..c]);
                    let name = name.split_whitespace().last().unwrap_or("");
                    out.push((name.to_string(), squeeze(&src[piece + c + 1..i])));
                }
                piece = i + 1;
            }
            _ => {}
        }
    }
    out
}

/// `s` trimmed, with each run of whitespace outside string literals made one space.
fn squeeze(s: &str) -> String {
    let (mut out, mut in_str, mut escaped) = (String::new(), false, false);
    for c in s.trim().chars() {
        if in_str {
            in_str = escaped || c != '"';
            escaped = !escaped && c == '\\';
        } else if c == '"' {
            in_str = true;
        } else if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Whether every value `expr` can take is a string literal of at most `limit` characters:
/// a literal, or a `?:` choice between such.
fn short_literal(expr: &str, limit: usize) -> bool {
    let e = expr.trim();
    let e = e
        .strip_prefix('(')
        .and_then(|e| e.strip_suffix(')'))
        .unwrap_or(e)
        .trim();
    if let Some((_, rest)) = split_top(e, '?') {
        return match split_top(rest, ':') {
            Some((a, b)) => short_literal(a, limit) && short_literal(b, limit),
            None => false,
        };
    }
    e.len() >= 2
        && e.starts_with('"')
        && e.ends_with('"')
        && !e[1..e.len() - 1].contains('"')
        && e[1..e.len() - 1].chars().count() <= limit
}

/// Splits at the first `sep` outside strings and brackets; for `:`, the one that closes this
/// `?` (nested choices skipped).
fn split_top(e: &str, sep: char) -> Option<(&str, &str)> {
    let (mut depth, mut nested, mut in_str) = (0i32, 0i32, false);
    let mut chars = e.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if in_str => {
                chars.next();
            }
            '"' => in_str = !in_str,
            _ if in_str => {}
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            '?' if depth == 0 && sep == ':' => nested += 1,
            ':' if depth == 0 && sep == ':' && nested > 0 => nested -= 1,
            c if c == sep && depth == 0 => return Some((&e[..i], &e[i + 1..])),
            _ => {}
        }
    }
    None
}

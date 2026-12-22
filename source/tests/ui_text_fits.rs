//! Every piece of text in the UI stays readable (#201): nothing is cut off unless the whole
//! text can still be read somewhere. This scans `ui/**/*.slint` for the shapes that cut text:
//!
//! - `elide`: a Text with `overflow: elide`.
//! - `fixed-width`: a Text with a fixed width and no wrap, which clips with no ellipsis.
//! - `no-wrap`: a Text with no wrap whose text is data or a long sentence. It widens the page,
//!   or runs past a popup's edge, instead of wrapping.
//! - `fixed-height`: a wrapping Text inside a box of fixed px height, which cuts its last lines.
//! - `combo-box`: a std ComboBox outside `widgets/fit-combobox.slint`. Its list is only as wide
//!   as the closed box, and elides longer options.
//! - `field-width`: a LineEdit with a px width: its placeholder doesn't grow with the font.
//! - `button`: a Button whose caption is data or longer than 24 characters. Buttons neither
//!   wrap nor elide.
//! - `scroll-height`: a scroll view whose content layout doesn't set
//!   `min-height: self.preferred-height`. A scroll view lays its content out at the min height,
//!   where Slint 1.19 measures a wrapped Text too short and cuts its last lines.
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
        "controls.slint",
        "button",
        "control.text == \"\" ? control.label : control.text",
        "an action's caption: glue.rs drops the note in brackets from a long name (caption), \
         and the label column beside it shows the whole name",
    ),
    (
        "widgets/macro-editor.slint",
        "button",
        "(at >= 0 ? names[at] : \"Pick a key\") + \"  ▾\"",
        "a key name, the longest about 110 px in a 140 px column",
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
    let mut found = Vec::new();
    for path in &files {
        let rel = path
            .strip_prefix(&ui)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(path).unwrap();
        found.extend(scan(&rel, &src));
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
        ("Text { width: 80px; text: \"a\"; }", "fixed-width"),
        (
            "Text { width: Theme.label-width; text: \"a\"; }",
            "fixed-width",
        ),
        ("Text { text: device.name; }", "no-wrap"),
        (
            "Text { text: \"A sentence long enough to widen a page\"; }",
            "no-wrap",
        ),
        (
            "Rectangle { height: 58px; VerticalLayout { Text { text: n; wrap: word-wrap; } } }",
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
    ];
    for (src, rule) in cases {
        let found = scan(
            "t.slint",
            &format!("component T inherits Rectangle {{ {src} }}"),
        );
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
    ];
    for src in fine {
        let found = scan(
            "t.slint",
            &format!("component T inherits Rectangle {{ {src} }}"),
        );
        assert!(found.is_empty(), "nothing on `{src}`: {found:?}");
    }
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

fn scan(file: &str, src: &str) -> Vec<Found> {
    let masked = mask(src);
    let m = masked.as_bytes();
    let line = |at: usize| src[..at].matches('\n').count() + 1;
    let mut found = Vec::new();
    let mut wrapping_texts = Vec::new(); // start offsets of Texts that wrap
    for (name, start, open) in elements(m) {
        let close = matching(m, open);
        let props = properties(src, m, open, close);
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
                let wraps = prop("wrap").is_some_and(|w| w != "no-wrap");
                if wraps {
                    wrapping_texts.push(start);
                }
                if prop("overflow") == Some("elide") {
                    hit("elide", text);
                } else if !wraps && prop("width").is_some_and(|w| !w.ends_with('%')) {
                    hit("fixed-width", text);
                } else if !wraps && has_text && !short_literal(text, 20) {
                    hit("no-wrap", text);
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
    }
    // a px `height` on a block that holds a wrapping Text
    for at in words(m, "height") {
        let rest = &masked[at + "height".len()..];
        let Some(value) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let value = value[..value.find(';').unwrap_or(0)].trim();
        let plain_px = value
            .strip_suffix("px")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'));
        if !plain_px {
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

/// Each element instance of the kinds the rules look at: (name, offset, offset of its `{`).
fn elements(m: &[u8]) -> Vec<(&'static str, usize, usize)> {
    let mut out = Vec::new();
    // ScrollPane: #189's wrapper around a ScrollView
    for name in [
        "Text",
        "ComboBox",
        "LineEdit",
        "Button",
        "ScrollView",
        "ScrollPane",
    ] {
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

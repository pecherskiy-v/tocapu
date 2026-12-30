//! Symbol text (§3.2) and the pure edits around it (§3.4).
//!
//! Line breaks are the LSP set: `\n`, `\r\n`, and a lone `\r`. A position at
//! `(line count, 0)` is the end of the file. A range end at character 0 on a
//! later line is exclusive, so the preceding line is the last line included.

use crate::lang::Lang;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub line: u64,
    pub character: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rebase {
    Applied,
    Unchanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Before,
    After,
}

/// The file changed after `expected` was taken. The caller may redo the call once.
#[derive(Debug, PartialEq, Eq)]
pub enum WriteError {
    Changed,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub size: u64,
    pub modified: SystemTime,
    pub hash: u64,
}

struct Line {
    start: usize,
    content_end: usize,
    end: usize,
}

fn split_lines(text: &str) -> Vec<Line> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes.get(i) {
            Some(b'\n') => {
                lines.push(Line {
                    start,
                    content_end: i,
                    end: i + 1,
                });
                i += 1;
                start = i;
            }
            Some(b'\r') => {
                let end = if bytes.get(i + 1) == Some(&b'\n') {
                    i + 2
                } else {
                    i + 1
                };
                lines.push(Line {
                    start,
                    content_end: i,
                    end,
                });
                i = end;
                start = i;
            }
            Some(_) => i += 1,
            None => break,
        }
    }
    if start < bytes.len() {
        lines.push(Line {
            start,
            content_end: bytes.len(),
            end: bytes.len(),
        });
    }
    lines
}

fn content<'a>(text: &'a str, line: &Line) -> &'a str {
    text.get(line.start..line.content_end).unwrap_or("")
}

pub fn line_contents(text: &str) -> Vec<String> {
    let lines = split_lines(text);
    lines
        .iter()
        .map(|line| content(text, line).to_string())
        .collect()
}

/// Bytes of whole lines `first..=last`, without the break after the last line.
/// That is the span `replace_lines` overwrites.
pub fn line_span(text: &str, first: usize, last: usize) -> Option<&str> {
    if first > last {
        return None;
    }
    let lines = split_lines(text);
    let start = lines.get(first)?.start;
    let end = lines.get(last)?.content_end;
    text.get(start..end)
}

fn horiz_ws(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn trim_start_ws(line: &str) -> &str {
    line.trim_start_matches(horiz_ws)
}

fn leading_ws(line: &str) -> &str {
    let rest = trim_start_ws(line);
    let cut = line.len().saturating_sub(rest.len());
    line.get(..cut).unwrap_or("")
}

fn unit_width(c: char, encoding: &str) -> u64 {
    if encoding == "utf-8" {
        c.len_utf8() as u64
    } else {
        c.len_utf16() as u64
    }
}

/// How many LSP units `text` takes up on one line.
pub fn width(text: &str, encoding: &str) -> u64 {
    text.chars().map(|c| unit_width(c, encoding)).sum()
}

/// The position of a byte offset, which must be a character boundary.
/// Inside a line break, and at its end, the position is the start of the next line.
pub fn byte_position(text: &str, byte: usize, encoding: &str) -> Option<Position> {
    if !text.is_char_boundary(byte) {
        return None;
    }
    let lines = split_lines(text);
    for (index, line) in lines.iter().enumerate() {
        if byte <= line.content_end {
            let character = width(&text[line.start..byte], encoding);
            return Some(Position {
                line: index as u64,
                character,
            });
        }
        if byte <= line.end {
            return Some(Position {
                line: index as u64 + 1,
                character: 0,
            });
        }
    }
    (byte == text.len()).then_some(Position {
        line: lines.len() as u64,
        character: 0,
    })
}

fn char_offset(content: &str, character: u64, encoding: &str) -> Option<usize> {
    let mut units = 0u64;
    for (index, ch) in content.char_indices() {
        if units == character {
            return Some(index);
        }
        if units > character {
            return None;
        }
        units += unit_width(ch, encoding);
    }
    if units == character {
        Some(content.len())
    } else {
        None
    }
}

fn position_byte(text: &str, lines: &[Line], pos: Position, encoding: &str) -> Option<usize> {
    if pos.line as usize == lines.len() && pos.character == 0 {
        return Some(text.len());
    }
    let line = lines.get(pos.line as usize)?;
    let offset = char_offset(content(text, line), pos.character, encoding)?;
    Some(line.start + offset)
}

#[derive(Clone, Debug)]
pub struct TextEdit {
    pub range: Range,
    pub new_text: String,
}

pub fn range_bytes(text: &str, range: Range, encoding: &str) -> Result<(usize, usize), String> {
    let lines = split_lines(text);
    let start =
        position_byte(text, &lines, range.start, encoding).ok_or("position outside file")?;
    let end = position_byte(text, &lines, range.end, encoding).ok_or("position outside file")?;
    if start > end {
        return Err("invalid range".into());
    }
    Ok((start, end))
}

pub fn apply_text_edits(text: &str, edits: &[TextEdit], encoding: &str) -> Result<String, String> {
    let mut ranges = Vec::with_capacity(edits.len());
    for edit in edits {
        let (start, end) = range_bytes(text, edit.range, encoding)?;
        ranges.push((start, end, &edit.new_text));
    }
    ranges.sort_by_key(|(start, end, _)| (*start, *end));
    if ranges
        .windows(2)
        .any(|w| w[0].1 > w[1].0 || w[0].0 == w[1].0)
    {
        return Err("overlapping edits".into());
    }
    let mut result = text.to_owned();
    for (start, end, replacement) in ranges.into_iter().rev() {
        result.replace_range(start..end, replacement);
    }
    Ok(result)
}

fn pos_cmp(a: Position, b: Position) -> std::cmp::Ordering {
    (a.line, a.character).cmp(&(b.line, b.character))
}

fn name_token(name: &str) -> &str {
    // rust-analyzer names a block `impl Trait for Type<T>`; its selection range is the type
    if let Some(rest) = name.rsplit('/').next().and_then(|n| n.strip_prefix("impl")) {
        let ty = rest.rsplit(" for ").next().unwrap_or(rest);
        let ty = ty.rsplit_once("> ").map_or(ty, |(_, t)| t).trim();
        let ty = ty.split('<').next().unwrap_or(ty);
        let ty = ty
            .trim_start_matches(['&', '*', '(', '['])
            .trim_start_matches("mut ");
        return ty.rsplit("::").next().unwrap_or(ty).trim();
    }
    let last = match name.rfind(['/', '.']) {
        Some(index) => name.get(index + 1..).unwrap_or(""),
        None => name,
    };
    swift_base(last)
}

/// sourcekit-lsp names a Swift function with its argument labels, `retry(_:after:)`
/// or `reset()`; the source spells only the base name there. C++'s `operator()`
/// and anything whose parentheses hold more than labels are left whole.
fn swift_base(name: &str) -> &str {
    let Some((base, rest)) = name.split_once('(') else {
        return name;
    };
    let Some(inside) = rest.strip_suffix(')') else {
        return name;
    };
    let ident = |s: &str| {
        s.chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && s.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    let labels = inside.is_empty()
        || (inside.ends_with(':') && inside[..inside.len() - 1].split(':').all(ident));
    if labels && ident(base) && base != "operator" {
        base
    } else {
        name
    }
}

fn disagree(name: &str) -> String {
    format!("the language server and the file disagree about {name}; nothing was changed")
}

fn shares(name: &str) -> String {
    format!("{name} shares its line with other code; edit it as text")
}

fn keyword_prefix(prefix: &str, words: &[&str], many: bool) -> bool {
    let rest = trim_start_ws(prefix);
    if rest.is_empty() {
        return true;
    }
    if !rest.ends_with(horiz_ws) {
        return false;
    }
    let parts: Vec<&str> = rest
        .split(horiz_ws)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return true;
    }
    if !many && parts.len() != 1 {
        return false;
    }
    parts.iter().all(|part| words.contains(part))
}

/// `export NAME=…`, `declare -r NAME=…`, `local x=1`, `function name() {`: one of the
/// keywords, then any `-flags`, nothing else (bash-language-server 5.6 starts a variable
/// at its name and a function at `function`).
fn bash_prefix(prefix: &str) -> bool {
    let text = trim_start_ws(prefix);
    if text.is_empty() {
        return true;
    }
    let mut keyword = false;
    text.split_whitespace().all(|word| {
        if [
            "function", "local", "declare", "typeset", "export", "readonly",
        ]
        .contains(&word)
        {
            keyword = true;
            true
        } else {
            keyword && word.starts_with('-') && word.len() > 1
        }
    }) && keyword
}

fn prefix_ok(prefix: &str, language: Lang) -> bool {
    match language {
        Lang::Go => keyword_prefix(prefix, &["type", "var", "const"], false),
        Lang::TypeScript | Lang::Vue => keyword_prefix(
            prefix,
            &["export", "default", "declare", "const", "let", "var"],
            true,
        ),
        Lang::Php => php_prefix(prefix),
        Lang::Dart => dart_prefix(prefix),
        Lang::Bash => bash_prefix(prefix),
        Lang::Rust | Lang::Python | Lang::Cpp | Lang::Kotlin | Lang::Swift => {
            prefix.chars().all(horiz_ws)
        }
    }
}

/// The analysis server starts a field's or getter's range at its name, after
/// `static final String` or `String get`, and a method's at its return type; the type
/// may be anyone's (`List<int>`, `Map<String, int>`), and annotations count as markers.
fn dart_prefix(prefix: &str) -> bool {
    let rest = trim_start_ws(prefix);
    if rest.is_empty() {
        return true;
    }
    if !rest.ends_with(horiz_ws) {
        return false;
    }
    let words: Vec<&str> = rest.split(horiz_ws).filter(|w| !w.is_empty()).collect();
    for word in words {
        if [
            "static",
            "final",
            "const",
            "late",
            "var",
            "get",
            "set",
            "external",
            "abstract",
            "covariant",
            "factory",
        ]
        .contains(&word)
            || word.starts_with('@')
        {
            continue;
        }
        let type_word = !word.is_empty()
            && word
                .chars()
                .all(|c| c.is_alphanumeric() || "_<>?,[]()".contains(c))
            && ![
                "return", "case", "else", "if", "for", "while", "switch", "assert", "throw",
                "yield", "await", "new", "print",
            ]
            .contains(&word);
        if !type_word {
            return false;
        }
    }
    true
}

/// Intelephense starts a property's range at `$name`, after `private static ?Type`, and a
/// function's at `name`, after `function`.
fn php_prefix(prefix: &str) -> bool {
    let rest = trim_start_ws(prefix);
    if rest.is_empty() {
        return true;
    }
    if !rest.ends_with(horiz_ws) {
        return false;
    }
    let words: Vec<&str> = rest.split(horiz_ws).filter(|w| !w.is_empty()).collect();
    if words.first() == Some(&"function") {
        return words.len() == 1;
    }
    let mut typed = false;
    for word in words {
        if [
            "public",
            "private",
            "protected",
            "static",
            "readonly",
            "var",
            "abstract",
            "final",
        ]
        .contains(&word)
        {
            continue;
        }
        // One type (`string`, `?int`, `Sample\Foo`, `int|string`, `array<int, string>`) may follow.
        if !typed
            && !word.is_empty()
            && word
                .chars()
                .all(|c| c.is_alphanumeric() || "_?\\|[],<>".contains(c))
            && ![
                "return", "echo", "print", "case", "throw", "new", "yield", "if", "else", "while",
                "for", "foreach", "switch",
            ]
            .contains(&word)
        {
            typed = true;
            continue;
        }
        return false;
    }
    true
}

fn suffix_ok(suffix: &str, language: Lang) -> bool {
    // bash-language-server (5.6) ranges a variable to the end of its assignment, so a value
    // may follow the name; it is answered here and the arms below never see it.
    if language == Lang::Bash {
        let trimmed = trim_start_ws(suffix);
        return suffix.starts_with('=') || trimmed.is_empty() || trimmed.starts_with('#');
    }
    let rest = match language {
        Lang::Rust | Lang::Python => suffix.strip_prefix(',').unwrap_or(suffix),
        Lang::TypeScript | Lang::Vue | Lang::Cpp | Lang::Php | Lang::Dart => {
            suffix.strip_prefix(';').unwrap_or(suffix)
        }
        Lang::Go | Lang::Kotlin | Lang::Swift => suffix,
        Lang::Bash => suffix,
    };
    let rest = trim_start_ws(rest);
    if rest.is_empty() {
        return true;
    }
    match language {
        Lang::Python | Lang::Bash => rest.starts_with('#'),
        Lang::Php => {
            rest.starts_with("//")
                || rest.starts_with('#')
                || rest
                    .strip_prefix("/*")
                    .and_then(|s| s.split_once("*/"))
                    .is_some_and(|(_, tail)| tail.chars().all(horiz_ws))
        }
        Lang::Cpp => {
            rest.starts_with("//")
                || rest
                    .strip_prefix("/*")
                    .and_then(|s| s.split_once("*/"))
                    .is_some_and(|(_, tail)| tail.chars().all(horiz_ws))
        }
        Lang::Rust
        | Lang::Go
        | Lang::TypeScript
        | Lang::Vue
        | Lang::Kotlin
        | Lang::Swift
        | Lang::Dart => rest.starts_with("//"),
    }
}

fn is_blank(line: &str) -> bool {
    line.chars().all(horiz_ws)
}

fn marker_line(line: &str, language: Lang) -> bool {
    let text = trim_start_ws(line);
    match language {
        Lang::Rust => text.starts_with("//") || text.starts_with("#["),
        Lang::Go => text.starts_with("//"),
        Lang::TypeScript | Lang::Vue => text.starts_with("//") || text.starts_with('@'),
        Lang::Python => text.starts_with('#') || text.starts_with('@'),
        Lang::Cpp => text.starts_with("//"),
        Lang::Php => text.starts_with("//") || text.starts_with('#'),
        Lang::Dart => text.starts_with("//") || text.starts_with('@'),
        Lang::Kotlin | Lang::Swift => text.starts_with("//") || text.starts_with('@'),
        // Not the shebang: nothing goes above it.
        Lang::Bash => text.starts_with('#') && !text.starts_with("#!"),
    }
}

fn block_open(line: &str, language: Lang) -> bool {
    let text = trim_start_ws(line);
    match language {
        Lang::Rust | Lang::Go | Lang::Cpp | Lang::Kotlin | Lang::Swift | Lang::Php | Lang::Dart => {
            text.starts_with("/*")
        }
        Lang::TypeScript | Lang::Vue => text.starts_with("/**"),
        Lang::Python | Lang::Bash => false,
    }
}

fn attach_above(lines: &[&str], first: usize, language: Lang) -> usize {
    let Some(anchor) = lines.get(first) else {
        return first;
    };
    let indent = leading_ws(anchor);
    let mut top = first;
    let mut index = first;
    while index > 0 {
        let above = index - 1;
        let Some(line) = lines.get(above) else {
            break;
        };
        if is_blank(line) {
            break;
        }
        if line.trim_end().ends_with("*/") {
            let mut open = above;
            let mut found = false;
            loop {
                if lines.get(open).is_some_and(|row| block_open(row, language)) {
                    found = true;
                    break;
                }
                if open == 0 {
                    break;
                }
                let Some(prev) = lines.get(open - 1) else {
                    break;
                };
                if is_blank(prev) {
                    break;
                }
                open -= 1;
            }
            if !found || leading_ws(lines.get(open).copied().unwrap_or("")) != indent {
                break;
            }
            top = open;
            index = open;
            continue;
        }
        if marker_line(line, language) && leading_ws(line) == indent {
            top = above;
            index = above;
            continue;
        }
        break;
    }
    top
}

/// First and last line (0-based, inclusive) of the symbol text, or a refusal.
pub fn symbol_text(
    text: &str,
    language: Lang,
    encoding: &str,
    range: Range,
    selection: Range,
    name: &str,
) -> Result<(usize, usize), String> {
    let raw = split_lines(text);
    let count = raw.len();
    let inside = |pos: Position| position_byte(text, &raw, pos, encoding).is_some();
    if !inside(range.start)
        || !inside(range.end)
        || !inside(selection.start)
        || !inside(selection.end)
    {
        return Err(disagree(name));
    }
    if pos_cmp(range.start, range.end) == std::cmp::Ordering::Greater
        || pos_cmp(selection.start, range.start) == std::cmp::Ordering::Less
        || pos_cmp(selection.end, range.end) == std::cmp::Ordering::Greater
        || pos_cmp(selection.start, selection.end) == std::cmp::Ordering::Greater
    {
        return Err(disagree(name));
    }
    let start_byte =
        position_byte(text, &raw, selection.start, encoding).ok_or_else(|| disagree(name))?;
    let end_byte =
        position_byte(text, &raw, selection.end, encoding).ok_or_else(|| disagree(name))?;
    let slice = text
        .get(start_byte..end_byte)
        .ok_or_else(|| disagree(name))?;
    let token = name_token(name);
    if token.is_empty() || !slice.contains(token) {
        return Err(disagree(name));
    }
    if range.start.line as usize >= count {
        return Err(disagree(name));
    }
    let start_line = range.start.line as usize;
    let (last_line, end_character, whole_last) =
        if range.end.line as usize == count && range.end.character == 0 {
            if count == 0 {
                return Err(disagree(name));
            }
            (count - 1, 0, true)
        } else if range.end.character == 0 && range.end.line as usize > start_line {
            (range.end.line as usize - 1, 0, true)
        } else {
            (range.end.line as usize, range.end.character, false)
        };
    if last_line < start_line || last_line >= count {
        return Err(disagree(name));
    }
    let first_row = raw.get(start_line).ok_or_else(|| disagree(name))?;
    let last_row = raw.get(last_line).ok_or_else(|| disagree(name))?;
    let first_text = content(text, first_row);
    let last_text = content(text, last_row);
    let start_off =
        char_offset(first_text, range.start.character, encoding).ok_or_else(|| disagree(name))?;
    let prefix = first_text.get(..start_off).ok_or_else(|| disagree(name))?;
    if !prefix_ok(prefix, language) {
        return Err(shares(name));
    }
    let suffix = if whole_last {
        ""
    } else {
        let end_off =
            char_offset(last_text, end_character, encoding).ok_or_else(|| disagree(name))?;
        last_text.get(end_off..).ok_or_else(|| disagree(name))?
    };
    if !suffix_ok(suffix, language) {
        return Err(shares(name));
    }
    let owned: Vec<String> = raw
        .iter()
        .map(|line| content(text, line).to_string())
        .collect();
    let borrowed: Vec<&str> = owned.iter().map(String::as_str).collect();
    let top = attach_above(&borrowed, start_line, language);
    Ok((top, last_line))
}

pub fn dominant_ending(text: &str) -> &'static str {
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes.get(i) == Some(&b'\r') && bytes.get(i + 1) == Some(&b'\n') {
            crlf += 1;
            i += 2;
        } else if bytes.get(i) == Some(&b'\n') {
            lf += 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if crlf > lf { "\r\n" } else { "\n" }
}

pub fn prepare_text(text: &str, ending: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push_str(ending);
        } else if ch == '\n' {
            out.push_str(ending);
        } else {
            out.push(ch);
        }
    }
    if let Some(stripped) = out.strip_suffix(ending) {
        stripped.to_string()
    } else {
        out
    }
}

pub fn rebase_indent(text: &str, target: &str) -> (String, Rebase) {
    let lines = split_lines(text);
    let Some(first) = lines.first() else {
        return (text.to_string(), Rebase::Unchanged);
    };
    let prefix = leading_ws(content(text, first));
    let uniform = lines.iter().all(|line| {
        let row = content(text, line);
        is_blank(row) || row.starts_with(prefix)
    });
    if !uniform {
        return (text.to_string(), Rebase::Unchanged);
    }
    let mut out = String::with_capacity(
        text.len()
            .saturating_add(target.len().saturating_mul(lines.len())),
    );
    for line in &lines {
        let row = content(text, line);
        let brk = text.get(line.content_end..line.end).unwrap_or("");
        if is_blank(row) {
            out.push_str(row);
        } else {
            out.push_str(target);
            out.push_str(row.get(prefix.len()..).unwrap_or(""));
        }
        out.push_str(brk);
    }
    (out, Rebase::Applied)
}

pub fn replace_lines(file: &str, first: usize, last: usize, prepared: &str) -> String {
    let lines = split_lines(file);
    if first > last || lines.get(last).is_none() {
        return file.to_string();
    }
    // Lines that open or close both texts alike keep their bytes, line endings included,
    // so a file with mixed endings changes only where the text does.
    let old = &lines[first..=last];
    let new: Vec<&str> = prepared
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let text = |l: &Line| file.get(l.start..l.content_end).unwrap_or("");
    let room = old.len().min(new.len()) - 1;
    let p = (0..room).take_while(|&i| text(&old[i]) == new[i]).count();
    let s = (0..room - p)
        .take_while(|&i| text(&old[old.len() - 1 - i]) == new[new.len() - 1 - i])
        .count();
    let mut out = String::with_capacity(file.len().saturating_add(prepared.len()));
    out.push_str(file.get(..old[p].start).unwrap_or(""));
    out.push_str(&new[p..new.len() - s].join(dominant_ending(file)));
    out.push_str(file.get(old[old.len() - 1 - s].content_end..).unwrap_or(""));
    out
}

pub fn insert_lines(file: &str, first: usize, last: usize, place: Place, prepared: &str) -> String {
    let lines = split_lines(file);
    if lines.is_empty() || first > last || lines.get(first).is_none() || lines.get(last).is_none() {
        return file.to_string();
    }
    let ending = dominant_ending(file);
    let multi = last > first;
    match place {
        Place::Before => insert_before(file, &lines, first, multi, ending, prepared),
        Place::After => insert_after(file, &lines, last, multi, ending, prepared),
    }
}

fn insert_before(
    file: &str,
    lines: &[Line],
    first: usize,
    multi: bool,
    ending: &str,
    prepared: &str,
) -> String {
    // the blank line that was above the symbol stays above the inserted lines
    let index = first;
    let extra_blank = multi;
    let Some(line) = lines.get(index) else {
        return file.to_string();
    };
    let prefix = file.get(..line.start).unwrap_or("");
    let suffix = file.get(line.start..).unwrap_or("");
    let mut out =
        String::with_capacity(file.len().saturating_add(prepared.len()).saturating_add(8));
    out.push_str(prefix);
    out.push_str(prepared);
    out.push_str(ending);
    if extra_blank {
        out.push_str(ending);
    }
    out.push_str(suffix);
    out
}

fn insert_after(
    file: &str,
    lines: &[Line],
    last: usize,
    multi: bool,
    ending: &str,
    prepared: &str,
) -> String {
    // the blank line that was below the symbol stays below the inserted lines
    let index = last;
    let extra_blank = multi;
    let Some(line) = lines.get(index) else {
        return file.to_string();
    };
    let head = file.get(..line.content_end).unwrap_or("");
    let existing = file.get(line.content_end..line.end).unwrap_or("");
    let tail = file.get(line.end..).unwrap_or("");
    let mut out =
        String::with_capacity(file.len().saturating_add(prepared.len()).saturating_add(8));
    out.push_str(head);
    if existing.is_empty() {
        out.push_str(ending);
    } else {
        out.push_str(existing);
    }
    if extra_blank {
        out.push_str(ending);
    }
    out.push_str(prepared);
    if tail.is_empty() {
        if !existing.is_empty() {
            out.push_str(ending);
        }
    } else {
        out.push_str(ending);
        out.push_str(tail);
    }
    out
}

pub fn read_source(path: &Path) -> Result<(bool, String), String> {
    let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
    let (bom, rest) = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (true, bytes.get(3..).unwrap_or(&[]))
    } else {
        (false, bytes.as_slice())
    };
    match String::from_utf8(rest.to_vec()) {
        Ok(text) => Ok((bom, text)),
        Err(_) => Err(format!(
            "{} is not valid UTF-8; nothing was changed",
            path.display()
        )),
    }
}

pub fn fingerprint(path: &Path) -> Result<Fingerprint, String> {
    let path = canonical_path(path)?;
    fingerprint_of(&path)
}

fn fingerprint_of(path: &Path) -> Result<Fingerprint, String> {
    let meta = std::fs::metadata(path).map_err(|err| err.to_string())?;
    let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
    let modified = meta.modified().map_err(|err| err.to_string())?;
    Ok(Fingerprint {
        size: meta.len(),
        modified,
        hash: hash_bytes(&bytes),
    })
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn canonical_path(path: &Path) -> Result<PathBuf, String> {
    let resolved = path.canonicalize().map_err(|err| err.to_string())?;
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest.to_string()));
        }
    }
    Ok(resolved)
}

fn remove_stale(dir: &Path, file_name: &str) {
    let prefix = format!(".{file_name}.tocapu-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Renames a file, but never over another one: it may have appeared since it was looked
/// for. A link fails where the name is taken, in one step; a file system without links
/// gets a look and a rename. Two names of one file (another case) are a plain rename.
pub fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if crate::php::same_file(from, to) {
        return std::fs::rename(from, to);
    }
    match std::fs::hard_link(from, to) {
        Ok(()) => std::fs::remove_file(from).inspect_err(|_| {
            let _ = std::fs::remove_file(to);
        }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) if std::fs::symlink_metadata(to).is_ok() => {
            Err(std::io::ErrorKind::AlreadyExists.into())
        }
        Err(_) => std::fs::rename(from, to),
    }
}

fn rename_over(tmp: &Path, dest: &Path) -> bool {
    let started = Instant::now();
    let mut pause = 50u64;
    loop {
        if std::fs::rename(tmp, dest).is_ok() {
            return true;
        }
        if started.elapsed() >= Duration::from_secs(2) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(pause));
        if started.elapsed() >= Duration::from_secs(2) {
            return false;
        }
        pause = pause.saturating_mul(2).min(800);
    }
}

/// A new file that (on Unix) only its owner can read until it is given the mode of the file it replaces.
pub fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

pub fn write_atomic(
    path: &Path,
    had_bom: bool,
    text: &str,
    expected: &Fingerprint,
) -> Result<(), WriteError> {
    let target = canonical_path(path).map_err(WriteError::Failed)?;
    let meta = std::fs::metadata(&target).map_err(|err| WriteError::Failed(err.to_string()))?;
    if meta.permissions().readonly() {
        return Err(WriteError::Failed(format!(
            "{} is read-only; nothing was changed",
            path.display()
        )));
    }
    let Some(file_name) = target.file_name().and_then(|name| name.to_str()) else {
        return Err(WriteError::Failed(format!(
            "{} is not valid UTF-8; nothing was changed",
            path.display()
        )));
    };
    let Some(dir) = target.parent() else {
        return Err(WriteError::Failed(format!(
            "{} is locked by another program; nothing was changed",
            path.display()
        )));
    };
    remove_stale(dir, file_name);
    let tmp = dir.join(format!(
        ".{file_name}.tocapu-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let write_result = (|| -> Result<(), String> {
        let mut file = create_private(&tmp).map_err(|err| err.to_string())?;
        if had_bom {
            file.write_all(&[0xEF, 0xBB, 0xBF])
                .map_err(|err| err.to_string())?;
        }
        file.write_all(text.as_bytes())
            .map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    })();
    if let Err(message) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(WriteError::Failed(message));
    }
    let current = match fingerprint_of(&target) {
        Ok(value) => value,
        Err(message) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(WriteError::Failed(message));
        }
    };
    if current != *expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(WriteError::Changed);
    }
    if !rename_over(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(WriteError::Failed(format!(
            "{} is locked by another program; nothing was changed",
            path.display()
        )));
    }
    Ok(())
}

pub struct Composed {
    pub file: String,
    pub line: String,
    /// 0-based inclusive lines the replacement or the inserted text occupies.
    pub new_first: usize,
    pub new_last: usize,
    pub as_given: bool,
    pub count: usize,
}

pub fn replace_message(
    name_path: &str,
    path: &str,
    old_first: usize,
    old_last: usize,
    new_first: usize,
    new_last: usize,
    as_given: bool,
) -> String {
    let mut line = format!(
        "replaced {name_path}, {path} {}-{} → {}-{}",
        old_first + 1,
        old_last + 1,
        new_first + 1,
        new_last + 1
    );
    if as_given {
        line.push('\n');
        line.push_str("text written as given (its lines are not uniformly indented)");
    }
    line
}

pub fn insert_message(
    name_path: &str,
    path: &str,
    count: usize,
    place: Place,
    first: usize,
    last: usize,
) -> String {
    let word = match place {
        Place::Before => "before",
        Place::After => "after",
    };
    format!(
        "inserted {count} lines {word} {name_path}, {path} {}-{}",
        first + 1,
        last + 1
    )
}

/// Where the anchor's symbol text starts after an insert into `file` (the text before the edit).
pub fn anchor_line_after_insert(
    file: &str,
    first: usize,
    last: usize,
    place: Place,
    count: usize,
) -> usize {
    match place {
        Place::After => first,
        Place::Before => {
            let lines = split_lines(file);
            let multi = last > first;
            let absorbed = multi
                && first > 0
                && lines
                    .get(first - 1)
                    .is_some_and(|line| is_blank(content(file, line)));
            let extra = usize::from(multi && !absorbed);
            first + count + extra
        }
    }
}

/// Lines the inserted text occupies, given the anchor's symbol-text range in the new file.
pub fn inserted_lines_beside(
    file: &str,
    anchor_first: usize,
    anchor_last: usize,
    place: Place,
    count: usize,
) -> Option<(usize, usize)> {
    if count == 0 || anchor_first > anchor_last {
        return None;
    }
    let rows = line_contents(file);
    let multi = anchor_last > anchor_first;
    let (start, end) = match place {
        Place::Before => {
            let end = if multi {
                let above = anchor_first.checked_sub(1)?;
                if !rows.get(above).is_some_and(|row| is_blank(row)) {
                    return None;
                }
                above.checked_sub(1)?
            } else {
                anchor_first.checked_sub(1)?
            };
            let start = end.checked_sub(count - 1)?;
            (start, end)
        }
        Place::After => {
            let start = if multi {
                let below = anchor_last.checked_add(1)?;
                if !rows.get(below).is_some_and(|row| is_blank(row)) {
                    return None;
                }
                anchor_last.checked_add(2)?
            } else {
                anchor_last.checked_add(1)?
            };
            let end = start.checked_add(count - 1)?;
            (start, end)
        }
    };
    if rows.get(start).is_none() || rows.get(end).is_none() {
        return None;
    }
    Some((start, end))
}

/// The edit after the symbol's line range is known: prepare, re-base, replace or insert.
pub fn compose_edit(
    file: &str,
    first: usize,
    last: usize,
    text: &str,
    place: Option<Place>,
    name_path: &str,
    path: &str,
) -> Composed {
    let ending = dominant_ending(file);
    let prepared = prepare_text(text, ending);
    let indent = line_contents(file)
        .get(first)
        .map(|row| leading_ws(row).to_string())
        .unwrap_or_default();
    let (prepared, rebase) = rebase_indent(&prepared, &indent);
    let count = split_lines(&prepared).len();
    if count == 0 || first > last {
        return Composed {
            file: file.to_string(),
            line: String::new(),
            new_first: first,
            new_last: last,
            as_given: false,
            count: 0,
        };
    }
    let as_given = rebase == Rebase::Unchanged;
    match place {
        None => {
            let new_file = replace_lines(file, first, last, &prepared);
            let new_first = first;
            let new_last = first + count - 1;
            let line = replace_message(name_path, path, first, last, new_first, new_last, as_given);
            Composed {
                file: new_file,
                line,
                new_first,
                new_last,
                as_given,
                count,
            }
        }
        Some(place) => {
            let new_file = insert_lines(file, first, last, place, &prepared);
            let (new_first, new_last) = inserted_span(file, first, last, place, count);
            let line = insert_message(name_path, path, count, place, new_first, new_last);
            Composed {
                file: new_file,
                line,
                new_first,
                new_last,
                as_given,
                count,
            }
        }
    }
}

fn inserted_span(
    file: &str,
    first: usize,
    last: usize,
    place: Place,
    count: usize,
) -> (usize, usize) {
    let lines = split_lines(file);
    let multi = last > first;
    match place {
        Place::Before => {
            let mut index = first;
            if multi
                && first > 0
                && lines
                    .get(first - 1)
                    .is_some_and(|line| is_blank(content(file, line)))
            {
                index = first - 1;
            }
            (index, index + count - 1)
        }
        Place::After => {
            let mut index = last;
            let mut extra_blank = multi;
            if multi
                && lines
                    .get(last + 1)
                    .is_some_and(|line| is_blank(content(file, line)))
            {
                index = last + 1;
                extra_blank = false;
            }
            let start = index + 1 + usize::from(extra_blank);
            (start, start + count - 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_edits_encoding_overlap_and_endings() {
        let edit = |start, end, replacement: &str| TextEdit {
            range: Range {
                start: Position {
                    line: 0,
                    character: start,
                },
                end: Position {
                    line: 0,
                    character: end,
                },
            },
            new_text: replacement.into(),
        };
        let input = "é😀 foo foo\r\nsecond\r\n";
        let edits = [edit(4, 7, "bar"), edit(8, 11, "baz")];
        assert_eq!(
            apply_text_edits(input, &edits, "utf-16").unwrap(),
            "é😀 bar baz\r\nsecond\r\n"
        );
        let edits = [edit(7, 10, "bar"), edit(11, 14, "baz")];
        assert_eq!(
            apply_text_edits(input, &edits, "utf-8").unwrap(),
            "é😀 bar baz\r\nsecond\r\n"
        );
        assert!(apply_text_edits(input, &[edit(4, 8, "x"), edit(7, 11, "y")], "utf-16").is_err());
        assert!(range_bytes(input, edits[0].range, "utf-16").is_ok());
        assert!(range_bytes(input, edit(2, 3, "x").range, "utf-16").is_err());
    }

    #[test]
    fn byte_positions_in_both_encodings() {
        let text = "é😀 foo\r\nsecond\n\rthird";
        assert_eq!(byte_position(text, 0, "utf-16"), Some(pos(0, 0)));
        let first_break = "é😀 foo".len();
        assert_eq!(byte_position(text, first_break, "utf-16"), Some(pos(0, 7)));
        assert_eq!(byte_position(text, first_break, "utf-8"), Some(pos(0, 10)));
        // Inside the `\r\n` break.
        assert_eq!(
            byte_position(text, first_break + 1, "utf-16"),
            Some(pos(1, 0))
        );
        let second = first_break + 2;
        assert_eq!(byte_position(text, second, "utf-16"), Some(pos(1, 0)));
        assert_eq!(byte_position(text, second + 3, "utf-8"), Some(pos(1, 3)));
        assert_eq!(byte_position(text, text.len(), "utf-16"), Some(pos(3, 5)));
        assert_eq!(byte_position(text, text.len() + 1, "utf-16"), None);
        // Inside `é`, which is two bytes.
        assert_eq!(byte_position(text, 1, "utf-16"), None);
        assert_eq!(byte_position("a\n", 2, "utf-16"), Some(pos(1, 0)));
        assert_eq!(byte_position("a\n", 3, "utf-16"), None);
        assert_eq!(width("é😀 foo", "utf-16"), 7);
        assert_eq!(width("é😀 foo", "utf-8"), 10);
        assert_eq!(width("", "utf-16"), 0);
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    fn pos(line: u64, character: u64) -> Position {
        Position { line, character }
    }

    fn range(start: Position, end: Position) -> Range {
        Range { start, end }
    }

    fn col(line: &str, byte: usize, encoding: &str) -> u64 {
        let mut units = 0u64;
        for (index, ch) in line.char_indices() {
            if index >= byte {
                break;
            }
            units += unit_width(ch, encoding);
        }
        units
    }

    fn at(text: &str, line: usize, needle: &str, encoding: &str) -> (u64, u64) {
        let rows = line_contents(text);
        let row = rows.get(line).expect("line");
        let byte = row.find(needle).expect("needle");
        let start = col(row, byte, encoding);
        let end = col(row, byte + needle.len(), encoding);
        (start, end)
    }

    fn ok_lines(
        text: &str,
        language: Lang,
        encoding: &str,
        symbol: Range,
        selection: Range,
        name: &str,
    ) -> (usize, usize) {
        symbol_text(text, language, encoding, symbol, selection, name).expect("symbol")
    }

    #[test]
    fn new_language_boundaries_and_comments() {
        for language in [Lang::Cpp, Lang::Kotlin, Lang::Swift] {
            assert!(prefix_ok(" \t", language));
            assert!(!prefix_ok("    case ", language));
            assert!(suffix_ok(" // comment", language));
            assert!(!suffix_ok(" other_code", language));
        }
        assert!(suffix_ok("; /* comment */", Lang::Cpp));
        assert!(!suffix_ok("; /* comment */ code", Lang::Cpp));
        assert_eq!(attach_above(&["// comment", "void f();"], 1, Lang::Cpp), 0);
        assert_eq!(
            attach_above(&["/** KDoc */", "class Foo"], 0, Lang::Kotlin),
            0
        );
        assert_eq!(
            attach_above(&["/// comment", "func f() {}"], 1, Lang::Swift),
            0
        );
        assert_eq!(
            attach_above(&["@Annotation", "class Foo"], 1, Lang::Kotlin),
            0
        );
    }

    #[test]
    fn php_property_after_modifiers_and_comments() {
        // Intelephense (1.14.4) ranges a property from `$name`, after its modifiers and type,
        // and a function from its name; the type may be anyone's.
        assert!(prefix_ok("    ", Lang::Php));
        assert!(prefix_ok("    private static ?string ", Lang::Php));
        assert!(prefix_ok("    public ", Lang::Php));
        assert!(prefix_ok("function ", Lang::Php));
        assert!(!prefix_ok("function f(", Lang::Php));
        assert!(!prefix_ok("    return ", Lang::Php));
        assert!(!prefix_ok("    string int ", Lang::Php));
        assert!(suffix_ok(";", Lang::Php));
        assert!(suffix_ok("; // comment", Lang::Php));
        assert!(suffix_ok("; # comment", Lang::Php));
        assert!(suffix_ok("; /* comment */", Lang::Php));
        assert!(!suffix_ok("; other_code", Lang::Php));
        let text = "<?php\nclass C {\n    private string $x = 'a'; // note\n}\n";
        let (start, end) = at(text, 2, "$x", "utf-8");
        let semi = at(text, 2, ";", "utf-8").0;
        assert_eq!(
            ok_lines(
                text,
                Lang::Php,
                "utf-8",
                range(pos(2, start), pos(2, semi)),
                range(pos(2, start), pos(2, end)),
                "$x"
            ),
            (2, 2)
        );
        // A range that starts below the doc comment takes the comment, and a `#` line above it, in.
        let text = "# leading\n/** doc */\nfunction f() {}\n";
        let (start, end) = at(text, 2, "f", "utf-8");
        assert_eq!(
            ok_lines(
                text,
                Lang::Php,
                "utf-8",
                range(pos(2, 0), pos(2, 15)),
                range(pos(2, start), pos(2, end)),
                "f"
            ),
            (0, 2)
        );
    }

    #[test]
    fn dart_field_after_type_and_annotations() {
        // The analysis server (3.14) ranges a field from its name, after `static final String`,
        // a getter after `String get`, and a method from its return type; types are anyone's.
        assert!(prefix_ok("  ", Lang::Dart));
        assert!(prefix_ok("  String ", Lang::Dart));
        assert!(prefix_ok("  static const Map<String, int> ", Lang::Dart));
        assert!(prefix_ok("  String get ", Lang::Dart));
        assert!(prefix_ok("@override ", Lang::Dart));
        assert!(!prefix_ok("  return ", Lang::Dart));
        assert!(!prefix_ok("  String x = ", Lang::Dart));
        assert!(suffix_ok(";", Lang::Dart));
        assert!(suffix_ok("; // comment", Lang::Dart));
        assert!(!suffix_ok("; other", Lang::Dart));
        let text = "class C {\n  /// The mark.\n  String punctuation = '!'; // note\n}\n";
        let (start, end) = at(text, 2, "punctuation", "utf-8");
        let semi = at(text, 2, ";", "utf-8").0;
        assert_eq!(
            ok_lines(
                text,
                Lang::Dart,
                "utf-8",
                range(pos(2, start), pos(2, semi)),
                range(pos(2, start), pos(2, end)),
                "punctuation"
            ),
            (1, 2)
        );
        assert_eq!(
            attach_above(&["@override", "void foo() {}"], 1, Lang::Dart),
            0
        );
        assert_eq!(attach_above(&["/// doc", "class Foo"], 1, Lang::Dart), 0);
    }

    #[test]
    fn bash_variable_after_keyword() {
        // bash-language-server (5.6) ranges a variable from its name to the end of its
        // assignment, after `export`, `declare -r`, `local`; a function from `function`.
        assert!(prefix_ok("", Lang::Bash));
        assert!(prefix_ok("  ", Lang::Bash));
        assert!(prefix_ok("export ", Lang::Bash));
        assert!(prefix_ok("declare -r ", Lang::Bash));
        assert!(prefix_ok("  local ", Lang::Bash));
        assert!(prefix_ok("function ", Lang::Bash));
        assert!(!prefix_ok("-r ", Lang::Bash));
        assert!(!prefix_ok("export -r x ", Lang::Bash));
        assert!(!prefix_ok("  echo ", Lang::Bash));
        assert!(suffix_ok("", Lang::Bash));
        assert!(suffix_ok("='a'", Lang::Bash));
        assert!(suffix_ok("=(1 2)", Lang::Bash));
        assert!(suffix_ok("='a' # note", Lang::Bash));
        assert!(!suffix_ok("; other", Lang::Bash));
        let text =
            "#!/bin/bash\nexport GREETING='hi'\n# Render it.\nrender() {\n  local who='you'\n}\n";
        let (start, end) = at(text, 1, "GREETING", "utf-8");
        let quote = at(text, 1, "'hi'", "utf-8").1;
        assert_eq!(
            ok_lines(
                text,
                Lang::Bash,
                "utf-8",
                range(pos(1, start), pos(1, quote)),
                range(pos(1, start), pos(1, end)),
                "GREETING"
            ),
            (1, 1)
        );
        let (start, end) = at(text, 3, "render", "utf-8");
        assert_eq!(
            ok_lines(
                text,
                Lang::Bash,
                "utf-8",
                range(pos(3, 0), pos(5, 1)),
                range(pos(3, start), pos(3, end)),
                "render"
            ),
            (2, 5)
        );
        // Nothing goes above a shebang.
        assert_eq!(
            attach_above(&["#!/bin/bash", "render() {"], 1, Lang::Bash),
            1
        );
    }

    #[test]
    fn rust_doc_attribute_and_field_comma() {
        let text = "/// doc\n#[derive(Debug)]\nfn foo() {}\n";
        let (start, end) = at(text, 2, "foo", "utf-8");
        let lines = ok_lines(
            text,
            Lang::Rust,
            "utf-8",
            range(
                pos(2, 0),
                pos(2, col(line_contents(text).get(2).unwrap(), 11, "utf-8")),
            ),
            range(pos(2, start), pos(2, end)),
            "foo",
        );
        assert_eq!(lines, (0, 2));

        let field = "struct S {\n    a: i32,\n}\n";
        let (start, _) = at(field, 1, "a", "utf-8");
        let row = line_contents(field).into_iter().nth(1).unwrap();
        let end = col(&row, row.find(',').unwrap(), "utf-8");
        assert_eq!(
            ok_lines(
                field,
                Lang::Rust,
                "utf-8",
                range(pos(1, start), pos(1, end)),
                range(pos(1, start), pos(1, start + 1)),
                "a",
            ),
            (1, 1)
        );
    }

    #[test]
    fn rust_enum_variant_shares_its_line() {
        let text = "enum E { A, B }\n";
        let (start, end) = at(text, 0, "A", "utf-8");
        let err = symbol_text(
            text,
            Lang::Rust,
            "utf-8",
            range(pos(0, start), pos(0, end)),
            range(pos(0, start), pos(0, end)),
            "A",
        )
        .unwrap_err();
        assert_eq!(err, "A shares its line with other code; edit it as text");
    }

    #[test]
    fn go_type_var_and_doc_comment() {
        let typed = "type X struct {\n    A int\n}\n";
        let (start, end) = at(typed, 0, "X", "utf-8");
        assert_eq!(
            ok_lines(
                typed,
                Lang::Go,
                "utf-8",
                range(pos(0, start), pos(2, 1)),
                range(pos(0, start), pos(0, end)),
                "X",
            ),
            (0, 2)
        );
        let var_line = "var x = 1\n";
        let (start, end) = at(var_line, 0, "x", "utf-8");
        let last = col(
            line_contents(var_line).first().unwrap(),
            var_line.trim_end().len(),
            "utf-8",
        );
        assert_eq!(
            ok_lines(
                var_line,
                Lang::Go,
                "utf-8",
                range(pos(0, start), pos(0, last)),
                range(pos(0, start), pos(0, end)),
                "x",
            ),
            (0, 0)
        );
        let func = "// Doc.\nfunc F() {}\n";
        let (start, end) = at(func, 1, "F", "utf-8");
        assert_eq!(
            ok_lines(
                func,
                Lang::Go,
                "utf-8",
                range(
                    pos(1, 0),
                    pos(1, col(line_contents(func).get(1).unwrap(), 11, "utf-8"))
                ),
                range(pos(1, start), pos(1, end)),
                "F",
            ),
            (0, 1)
        );
        let method = "func (s *Server) Start() {}\n";
        let (start, end) = at(method, 0, "Start", "utf-8");
        let full = col(
            line_contents(method).first().unwrap(),
            method.trim_end().len(),
            "utf-8",
        );
        for name in ["Server/Start", "(*Server).Start"] {
            assert_eq!(
                ok_lines(
                    method,
                    Lang::Go,
                    "utf-8",
                    range(pos(0, 0), pos(0, full)),
                    range(pos(0, start), pos(0, end)),
                    name,
                ),
                (0, 0)
            );
        }
    }

    #[test]
    fn typescript_export_const_jsdoc_decorator_and_shared_const() {
        let arrow = "export const a = () => { return 1 };\n";
        let (name_at, name_end) = at(arrow, 0, "a", "utf-8");
        let row = line_contents(arrow).into_iter().next().unwrap();
        let body_end = col(&row, row.rfind(';').unwrap(), "utf-8");
        assert_eq!(
            ok_lines(
                arrow,
                Lang::TypeScript,
                "utf-8",
                range(pos(0, name_at), pos(0, body_end)),
                range(pos(0, name_at), pos(0, name_end)),
                "a",
            ),
            (0, 0)
        );

        let method = "class C {\n  /**\n   * doc\n   */\n  @dec\n  m() {}\n}\n";
        let (start, end) = at(method, 5, "m", "utf-8");
        let sig = line_contents(method).into_iter().nth(5).unwrap();
        let sig_end = col(&sig, sig.len(), "utf-8");
        assert_eq!(
            ok_lines(
                method,
                Lang::TypeScript,
                "utf-8",
                range(pos(5, 0), pos(5, sig_end)),
                range(pos(5, start), pos(5, end)),
                "m",
            ),
            (1, 5)
        );

        let shared = "const a = 1, b = 2;\n";
        let (start, end) = at(shared, 0, "a = 1", "utf-8");
        let err = symbol_text(
            shared,
            Lang::TypeScript,
            "utf-8",
            range(pos(0, start), pos(0, end)),
            range(pos(0, start), pos(0, start + 1)),
            "a",
        )
        .unwrap_err();
        assert_eq!(err, "a shares its line with other code; edit it as text");
    }

    #[test]
    fn python_decorators_and_hash_comment() {
        let text = "# note\n@a\n@b\ndef f():\n    pass\n";
        let (start, end) = at(text, 3, "f", "utf-8");
        assert_eq!(
            ok_lines(
                text,
                Lang::Python,
                "utf-8",
                range(pos(3, 0), pos(4, col("    pass", 8, "utf-8"))),
                range(pos(3, start), pos(3, end)),
                "f",
            ),
            (0, 4)
        );
    }

    #[test]
    fn end_of_file_crlf_and_accented_name() {
        let text = "fn foo() {}\n";
        let (start, end) = at(text, 0, "foo", "utf-8");
        assert_eq!(
            ok_lines(
                text,
                Lang::Rust,
                "utf-8",
                range(pos(0, 0), pos(1, 0)),
                range(pos(0, start), pos(0, end)),
                "foo",
            ),
            (0, 0)
        );
        let crlf = "/// doc\r\nfn foo() {}\r\n";
        let (start, end) = at(crlf, 1, "foo", "utf-8");
        assert_eq!(
            ok_lines(
                crlf,
                Lang::Rust,
                "utf-8",
                range(pos(1, 0), pos(1, 11)),
                range(pos(1, start), pos(1, end)),
                "foo",
            ),
            (0, 1)
        );
        let marked = "éfoo\n";
        for encoding in ["utf-8", "utf-16"] {
            let (start, end) = at(marked, 0, "foo", encoding);
            let line_end = col(
                line_contents(marked).first().unwrap(),
                "éfoo".len(),
                encoding,
            );
            assert_eq!(
                ok_lines(
                    marked,
                    Lang::Rust,
                    encoding,
                    range(pos(0, 0), pos(0, line_end)),
                    range(pos(0, start), pos(0, end)),
                    "foo",
                ),
                (0, 0),
                "{encoding}"
            );
        }
    }

    #[test]
    fn selection_outside_range_disagrees() {
        let text = "fn foo() {}\n";
        let err = symbol_text(
            text,
            Lang::Rust,
            "utf-8",
            range(pos(0, 3), pos(0, 6)),
            range(pos(0, 0), pos(0, 2)),
            "foo",
        )
        .unwrap_err();
        assert_eq!(
            err,
            "the language server and the file disagree about foo; nothing was changed"
        );
    }

    fn round_trip(file: &str, first: usize, last: usize, own: &str) {
        let ending = dominant_ending(file);
        let prepared = prepare_text(own, ending);
        assert_eq!(
            replace_lines(file, first, last, &prepared),
            file,
            "{file:?}"
        );
    }

    #[test]
    fn replace_round_trip_endings() {
        round_trip("fn a() {}\nfn b() {}\n", 0, 0, "fn a() {}\n");
        round_trip("fn a() {}\nfn b() {}\n", 1, 1, "fn b() {}\n");
        round_trip("fn a() {}\nfn b() {}", 0, 0, "fn a() {}\n");
        round_trip("fn a() {}\nfn b() {}", 1, 1, "fn b() {}");
        round_trip("fn a() {\r\n}\r\nfn b() {}\r\n", 0, 1, "fn a() {\r\n}\r\n");
        round_trip("fn a() {\r\n}\r\nfn b() {}", 0, 1, "fn a() {\r\n}\r\n");
        round_trip("fn a() {\r\n}\r\n", 0, 1, "fn a() {\r\n}\r\n");
        round_trip("fn a() {}\nfn b() {}\r\n", 0, 0, "fn a() {}\n");
        round_trip("fn a() {}\nfn b() {}\r\n", 1, 1, "fn b() {}\r\n");
        round_trip(
            "fn a() {\n    x\n}\nfn b() {}\r\n",
            0,
            2,
            "fn a() {\n    x\n}\n",
        );
        let lone = "a\rb\rc";
        assert_eq!(dominant_ending(lone), "\n");
        assert_eq!(replace_lines(lone, 0, 0, "a"), lone);
        assert_eq!(replace_lines(lone, 2, 2, "c"), lone);
    }

    #[test]
    fn rebase_uniform_and_short_line() {
        let (out, how) = rebase_indent("fn a() {\n    x\n}\n", "    ");
        assert_eq!(how, Rebase::Applied);
        assert_eq!(out, "    fn a() {\n        x\n    }\n");
        let text = "    fn a() {\nx\n    }\n";
        let (out, how) = rebase_indent(text, "x");
        assert_eq!(how, Rebase::Unchanged);
        assert_eq!(out, text);
        assert_eq!(prepare_text("a\r\nb\n", "\r\n"), "a\r\nb");
        assert_eq!(prepare_text("a\nb", "\n"), "a\nb");
    }

    #[test]
    fn replace_keeps_unchanged_line_bytes() {
        let file = "a\r\nfn f() {\n    x\r\n}\nb";
        assert_eq!(
            replace_lines(file, 1, 3, "fn f() {\n    y\n    x\n}"),
            "a\r\nfn f() {\n    y\n    x\r\n}\nb"
        );
        assert_eq!(replace_lines(file, 1, 3, "fn f() {\n    x\n}"), file);
        assert_eq!(
            replace_lines(file, 4, 4, "c\nd"),
            "a\r\nfn f() {\n    x\r\n}\nc\nd"
        );
    }

    #[test]
    fn impl_names() {
        for (name, want) in [
            ("impl Arm", "Arm"),
            ("impl Memory<'_>", "Memory"),
            ("impl fmt::Display for Error", "Error"),
            ("impl<T> From<T> for Wrap<T>", "Wrap"),
            ("impl<'a> Lexer<'a>", "Lexer"),
            ("mod/impl Foo for &mut bar::Baz", "Baz"),
            ("Server/Start", "Start"),
            ("LoaderRules/canRetryChunk(attempt:)", "canRetryChunk"),
            (
                "LoaderRules/retryAfterSeconds(_:nowEpoch:)",
                "retryAfterSeconds",
            ),
            ("Room/reset()", "reset"),
            ("Vec/operator()", "operator()"),
            ("f(int x)", "f(int x)"),
        ] {
            assert_eq!(name_token(name), want, "{name}");
        }
    }

    #[test]
    fn insert_blank_lines_and_final_newline() {
        let multi = "fn a() {\n}\nfn b() {\n}\n";
        let inserted = "fn c() {\n}";
        assert_eq!(
            insert_lines(multi, 0, 1, Place::After, inserted),
            "fn a() {\n}\n\nfn c() {\n}\nfn b() {\n}\n"
        );
        assert_eq!(
            insert_lines(multi, 2, 3, Place::Before, inserted),
            "fn a() {\n}\nfn c() {\n}\n\nfn b() {\n}\n"
        );
        let separated = "fn a() {\n}\n\nfn b() {\n}\n";
        assert_eq!(
            insert_lines(separated, 0, 1, Place::After, inserted),
            "fn a() {\n}\n\nfn c() {\n}\n\nfn b() {\n}\n"
        );
        assert_eq!(
            insert_lines(separated, 3, 4, Place::Before, inserted),
            "fn a() {\n}\n\nfn c() {\n}\n\nfn b() {\n}\n"
        );
        let single = "fn a() {}\nfn b() {}\n";
        assert_eq!(
            insert_lines(single, 0, 0, Place::After, "fn c() {}"),
            "fn a() {}\nfn c() {}\nfn b() {}\n"
        );
        assert_eq!(
            insert_lines(single, 1, 1, Place::Before, "fn c() {}"),
            "fn a() {}\nfn c() {}\nfn b() {}\n"
        );
        assert_eq!(
            insert_lines("fn a() {}", 0, 0, Place::After, "fn b() {}"),
            "fn a() {}\nfn b() {}"
        );
        let lone = "a\rb";
        assert_eq!(insert_lines(lone, 1, 1, Place::After, "c"), "a\rb\nc");
        assert_eq!(insert_lines(lone, 0, 0, Place::Before, "z"), "z\na\rb");
    }

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp")
                .join(format!(
                    "edit-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Ordering::Relaxed)
                ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            if let Ok(entries) = std::fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Ok(meta) = std::fs::metadata(&path) {
                        let mut perms = meta.permissions();
                        if perms.readonly() {
                            #[allow(clippy::permissions_set_readonly_false)] // test cleanup
                            perms.set_readonly(false);
                            let _ = std::fs::set_permissions(&path, perms);
                        }
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn atomic_round_trip_refusals_and_cleanup() {
        let tmp = Tmp::new();
        let plain = tmp.0.join("plain.rs");
        std::fs::write(&plain, b"fn a() {}\n").unwrap();
        let (bom, text) = read_source(&plain).unwrap();
        assert!(!bom);
        let fp = fingerprint(&plain).unwrap();
        write_atomic(&plain, false, &text, &fp).unwrap();
        assert_eq!(std::fs::read(&plain).unwrap(), b"fn a() {}\n");

        let marked = tmp.0.join("marked.rs");
        std::fs::write(&marked, b"\xEF\xBB\xBFfn a() {}\n").unwrap();
        let (bom, text) = read_source(&marked).unwrap();
        assert!(bom);
        assert_eq!(text, "fn a() {}\n");
        let fp = fingerprint(&marked).unwrap();
        std::fs::write(tmp.0.join(".marked.rs.tocapu-stale.tmp"), b"old").unwrap();
        write_atomic(&marked, true, &text, &fp).unwrap();
        assert_eq!(std::fs::read(&marked).unwrap(), b"\xEF\xBB\xBFfn a() {}\n");
        assert!(
            std::fs::read_dir(&tmp.0)
                .unwrap()
                .flatten()
                .all(|entry| !entry.file_name().to_string_lossy().contains(".tmp"))
        );

        let bad = tmp.0.join("bad.rs");
        std::fs::write(&bad, [0xFF, 0xFE, 0x00]).unwrap();
        let err = read_source(&bad).unwrap_err();
        assert!(err.contains("is not valid UTF-8"));
        assert!(err.contains("nothing was changed"));
        assert_eq!(std::fs::read(&bad).unwrap(), [0xFF, 0xFE, 0x00]);

        let frozen = tmp.0.join("frozen.rs");
        std::fs::write(&frozen, b"keep").unwrap();
        let mut perms = std::fs::metadata(&frozen).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&frozen, perms).unwrap();
        let fp = fingerprint(&frozen).unwrap();
        match write_atomic(&frozen, false, "nope", &fp) {
            Err(WriteError::Failed(message)) => {
                assert!(message.contains("is read-only"));
                assert!(message.contains("nothing was changed"));
            }
            other => panic!("expected read-only, got {other:?}"),
        }
        assert_eq!(std::fs::read(&frozen).unwrap(), b"keep");

        let live = tmp.0.join("live.rs");
        std::fs::write(&live, b"one").unwrap();
        let fp = fingerprint(&live).unwrap();
        std::fs::write(&live, b"two").unwrap();
        assert_eq!(
            write_atomic(&live, false, "one", &fp).unwrap_err(),
            WriteError::Changed
        );
        assert_eq!(std::fs::read(&live).unwrap(), b"two");
    }

    #[test]
    fn compose_replace_same_text_keeps_lf_and_crlf() {
        for file in ["fn a() {}\nfn b() {}\n", "fn a() {}\r\nfn b() {}\r\n"] {
            let span = line_span(file, 0, 0).expect("span");
            let out = compose_edit(file, 0, 0, span, None, "a", "a.rs");
            assert_eq!(out.file, file, "{file:?}");
            assert_eq!(out.line, "replaced a, a.rs 1-1 → 1-1");
            let mut with_break = span.to_string();
            with_break.push_str(dominant_ending(file));
            let out = compose_edit(file, 0, 0, &with_break, None, "a", "a.rs");
            assert_eq!(out.file, file, "{file:?}");
        }
    }

    #[test]
    fn compose_rebases_method_pasted_at_column_zero() {
        let file = "impl Foo {\n    fn bar() {\n        x\n    }\n}\n";
        let out = compose_edit(
            file,
            1,
            3,
            "fn bar() {\n    y\n}",
            None,
            "Foo/bar",
            "src/a.rs",
        );
        assert_eq!(
            out.file,
            "impl Foo {\n    fn bar() {\n        y\n    }\n}\n"
        );
        assert_eq!(out.line, "replaced Foo/bar, src/a.rs 2-4 → 2-4");
        let file = "fn a() {\n    x\n}\n";
        let text = "    fn a() {\nx\n    }\n";
        let out = compose_edit(file, 0, 2, text, None, "a", "a.rs");
        assert_eq!(out.file, "    fn a() {\nx\n    }\n");
        assert_eq!(
            out.line,
            "replaced a, a.rs 1-3 → 1-3\ntext written as given (its lines are not uniformly indented)"
        );
    }

    #[test]
    fn compose_insert_before_go_doc_and_after_multiline() {
        let file = "package p\n\n// Doc.\nfunc F() {\n}\n";
        let (start, end) = at(file, 3, "F", "utf-8");
        let (first, last) = ok_lines(
            file,
            Lang::Go,
            "utf-8",
            range(pos(3, 0), pos(5, 0)),
            range(pos(3, start), pos(3, end)),
            "F",
        );
        assert_eq!((first, last), (2, 4));
        let out = compose_edit(
            file,
            first,
            last,
            "func G() {}\n",
            Some(Place::Before),
            "F",
            "p.go",
        );
        assert_eq!(
            out.file,
            "package p\n\nfunc G() {}\n\n// Doc.\nfunc F() {\n}\n"
        );
        let g = out.file.find("func G()").expect("inserted");
        let doc = out.file.find("// Doc.").expect("doc");
        assert!(g < doc);
        assert_eq!(out.line, "inserted 1 lines before F, p.go 2-2");

        let multi = "func F() {\n}\nfunc G() {}\n";
        let out = compose_edit(
            multi,
            0,
            1,
            "func H() {}\n",
            Some(Place::After),
            "F",
            "p.go",
        );
        assert_eq!(out.file, "func F() {\n}\n\nfunc H() {}\nfunc G() {}\n");
        assert_eq!(out.line, "inserted 1 lines after F, p.go 4-4");
    }

    #[test]
    fn a_move_takes_no_other_files_name() {
        let dir = std::env::temp_dir().join(format!("tocapu-move-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = (dir.join("A.php"), dir.join("B.php"), dir.join("C.php"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        assert!(move_file(&a, &b).is_err());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b");
        move_file(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "a");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

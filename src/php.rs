//! PHP: a rename built from references (§3.7), for a server that offers none.
//!
//! The free Intelephense answers `renameProvider: false`, and its references are
//! what it has instead: every use, with the declaration once asked for. So a
//! rename is one edit per reference, all or nothing. What is judged from text
//! alone is here and tested; `tools::rename` makes the requests and takes the
//! path every rename takes to disk.

use crate::edit::{Position, Range, TextEdit};
use crate::json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Words PHP will not take as a name (PHP 8 manual: "List of Keywords", the
/// reserved type names, the compile-time constants, `self`, `parent`, `this`).
pub const RESERVED: &[&str] = &[
    "abstract",
    "and",
    "array",
    "as",
    "break",
    "callable",
    "case",
    "catch",
    "class",
    "clone",
    "const",
    "continue",
    "declare",
    "default",
    "die",
    "do",
    "echo",
    "else",
    "elseif",
    "empty",
    "enddeclare",
    "endfor",
    "endforeach",
    "endif",
    "endswitch",
    "endwhile",
    "enum",
    "eval",
    "exit",
    "extends",
    "final",
    "finally",
    "fn",
    "for",
    "foreach",
    "function",
    "global",
    "goto",
    "if",
    "implements",
    "include",
    "include_once",
    "instanceof",
    "insteadof",
    "interface",
    "isset",
    "list",
    "match",
    "namespace",
    "new",
    "or",
    "parent",
    "print",
    "private",
    "protected",
    "public",
    "readonly",
    "require",
    "require_once",
    "return",
    "self",
    "static",
    "switch",
    "throw",
    "trait",
    "try",
    "unset",
    "use",
    "var",
    "while",
    "xor",
    "yield",
    "__halt_compiler",
    "bool",
    "int",
    "float",
    "string",
    "null",
    "true",
    "false",
    "void",
    "iterable",
    "object",
    "resource",
    "numeric",
    "mixed",
    "never",
    "__CLASS__",
    "__DIR__",
    "__FILE__",
    "__FUNCTION__",
    "__LINE__",
    "__METHOD__",
    "__NAMESPACE__",
    "__TRAIT__",
    "this",
];

/// Methods whose name PHP itself calls (PHP 8 manual: "Magic Methods").
pub const MAGIC: &[&str] = &[
    "__construct",
    "__destruct",
    "__call",
    "__callStatic",
    "__get",
    "__set",
    "__isset",
    "__unset",
    "__sleep",
    "__wakeup",
    "__serialize",
    "__unserialize",
    "__toString",
    "__invoke",
    "__set_state",
    "__clone",
    "__debugInfo",
    "__autoload",
];

/// File types that may hold a name as text: templates and configuration.
pub const SCAN_EXTENSIONS: &[&str] = &["php", "yml", "yaml", "xml", "twig", "neon"];

fn ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii()
}

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

pub fn reserved(word: &str) -> bool {
    RESERVED.iter().any(|w| w.eq_ignore_ascii_case(word))
}

pub fn magic(name: &str) -> bool {
    MAGIC.contains(&name)
}

/// Why `name` cannot be a new PHP name. `$` is not part of it: the caller strips it.
pub fn check_new_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("the new name is empty".into());
    }
    let mut chars = name.chars();
    if !chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii())
    {
        return Err(format!(
            "{name:?} is not a PHP identifier: it must start with a letter, _ or a non-ASCII character"
        ));
    }
    if !chars.all(ident_char) {
        return Err(format!(
            "{name:?} is not a PHP identifier: it may hold letters, digits, _ and non-ASCII characters only"
        ));
    }
    if name.starts_with("__") {
        return Err(format!(
            "{name:?} starts with __: PHP reserves those names for magic methods"
        ));
    }
    if reserved(name) {
        return Err(format!("{name:?} is a reserved word in PHP"));
    }
    Ok(())
}

/// PHP compares class, method, function and constant names without case; variables,
/// parameters and properties with it.
pub fn same_name(a: &str, b: &str, variable: bool) -> bool {
    if variable {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

/// A class, interface, trait or enum as `tools::kind` names it (Intelephense
/// reports a trait as a module, and a namespace as one too).
pub fn class_like(kind: &str) -> bool {
    matches!(kind, "class" | "interface" | "enum" | "struct" | "module")
}

/// PSR-4 ties a class-like's name to its file's: this file is renamed too.
pub fn file_carries_name(file: &Path, name: &str) -> bool {
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    stem.eq_ignore_ascii_case(name)
}

/// Where the file of a class-like goes when its stem is the old name: the same folder,
/// the new name, the same extension. `Ok(None)`: the file is not named after the
/// class-like and keeps its name. `Err`: the file cannot be renamed, so nothing is: a
/// file of the new name exists already (the same file under another case is a rename
/// of the case only), or the folder is read-only.
pub fn moved_file(file: &Path, old: &str, new: &str) -> Result<Option<PathBuf>, String> {
    if !file_carries_name(file, old) {
        return Ok(None);
    }
    let extension = file.extension().and_then(|e| e.to_str()).unwrap_or("php");
    let to = file.with_file_name(format!("{new}.{extension}"));
    if std::fs::symlink_metadata(&to).is_ok() && !same_file(file, &to) {
        return Err(format!(
            "the file would be renamed to {}, which exists already",
            to.display()
        ));
    }
    let folder = file.parent().unwrap_or(file);
    if std::fs::metadata(folder).is_ok_and(|m| m.permissions().readonly()) {
        return Err(format!(
            "the file would be renamed, but the folder {} is read-only",
            folder.display()
        ));
    }
    Ok(Some(to))
}

/// Whether two paths name one file: the same file under another case, on a file system
/// that compares names without case.
pub fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (a.canonicalize(), b.canonicalize()) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
    }
}

/// File types that may hold a PHP file's name as text: `composer.json`, a `.inc`, a README.
pub const FILE_NAME_EXTENSIONS: &[&str] = &["json", "inc", "md", "txt", "dist"];

/// Whether `line` holds the file name `Old.php` as text, not as part of a longer name
/// (`XOld.php`, `Old.php5`), compared without case.
pub fn holds_file_name(line: &str, file_name: &str) -> bool {
    let hay = line.to_ascii_lowercase();
    let needle = file_name.to_ascii_lowercase();
    let bytes = hay.as_bytes();
    let mut at = 0;
    while let Some(found) = hay[at..].find(needle.as_str()) {
        let start = at + found;
        let end = start + needle.len();
        let before = start > 0 && ident_byte(bytes[start - 1]);
        // Not `Old.php.bak` or `Old.php5`: another file's name.
        let after = bytes.get(end).is_some_and(|b| ident_byte(*b))
            || (bytes.get(end) == Some(&b'.')
                && bytes.get(end + 1).is_some_and(|b| ident_byte(*b)));
        if !before && !after {
            return true;
        }
        at = end;
    }
    false
}

/// Whether a line of PHP is a comment: nothing on it runs.
pub fn comment_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
}

/// Uses of `old` as a member that the server may have missed in a line of PHP: the byte
/// offset of each name. `member` is `tools::kind`'s name of the renamed symbol: for a
/// method `->old(`, `?->old(`, `::old(`, and `'old'` after a comma or a `=>` (a callable
/// such as `[$x, 'old']`); for a property `->old` and `::$old`; for a constant `::old`.
/// Methods and constants are compared without case as PHP spells them, properties with.
pub fn possible_uses(line: &str, old: &str, member: &str) -> Vec<usize> {
    if !matches!(member, "method" | "field" | "constant") {
        return Vec::new();
    }
    let fold = member != "field";
    let hay = if fold {
        line.to_ascii_lowercase()
    } else {
        line.to_owned()
    };
    let name = if fold {
        old.to_ascii_lowercase()
    } else {
        old.to_owned()
    };
    let bytes = hay.as_bytes();
    let space = |b: u8| b == b' ' || b == b'\t';
    // The name is a whole word, preceded by an operator, with whitespace allowed between.
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = hay[at..].find(name.as_str()) {
        let start = at + found;
        let end = start + name.len();
        at = end;
        if (start > 0 && ident_byte(bytes[start - 1]))
            || bytes.get(end).is_some_and(|b| ident_byte(*b))
        {
            continue;
        }
        // Before the name: whitespace, a `$` (a static property), whitespace, the operator.
        let mut p = start;
        while p > 0 && space(bytes[p - 1]) {
            p -= 1;
        }
        let dollar = p > 0 && bytes[p - 1] == b'$';
        if dollar {
            p -= 1;
            while p > 0 && space(bytes[p - 1]) {
                p -= 1;
            }
        }
        let arrow = p >= 2 && &bytes[p - 2..p] == b"->";
        let colon = p >= 2 && &bytes[p - 2..p] == b"::";
        // What follows the name, after whitespace.
        let mut after = end;
        while bytes.get(after).is_some_and(|b| space(*b)) {
            after += 1;
        }
        let called = bytes.get(after) == Some(&b'(');
        // A callable: `[$x, 'old']`, `array($this, 'old')`, `'callback' => 'old'`.
        let callable = start > 0
            && matches!(bytes[start - 1], b'\'' | b'"')
            && bytes.get(end) == Some(&bytes[start - 1])
            && {
                let mut q = start - 1;
                while q > 0 && space(bytes[q - 1]) {
                    q -= 1;
                }
                q > 0 && (bytes[q - 1] == b',' || (q >= 2 && &bytes[q - 2..q] == b"=>"))
            };
        let taken = match member {
            "method" => ((arrow || colon) && called) || callable,
            "field" => (arrow && !dollar && !called) || (colon && dollar),
            _ => colon && !dollar && !called,
        };
        if taken {
            out.push(start);
        }
    }
    out
}

/// What the text under a reference's range holds, for an old name `old`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameAt {
    /// Exactly the old name.
    Bare,
    /// The old name after a prefix of so many LSP units: `$foo`, `->foo`, `\App\Foo`.
    Prefixed(u64),
    /// Another name (an alias from `use X as Y`): left alone.
    Other,
}

pub fn name_at(text: &str, old: &str, encoding: &str) -> NameAt {
    if text == old {
        return NameAt::Bare;
    }
    let Some(prefix) = text.strip_suffix(old) else {
        return NameAt::Other;
    };
    if prefix.contains(['\r', '\n']) {
        return NameAt::Other;
    }
    let prefix = prefix
        .strip_suffix("->")
        .or_else(|| prefix.strip_suffix('$'))
        .unwrap_or(prefix);
    if prefix.is_empty() || namespace_prefix(prefix) {
        NameAt::Prefixed(crate::edit::width(text, encoding) - crate::edit::width(old, encoding))
    } else {
        NameAt::Other
    }
}

/// `\App\`, `App\Sub\`, `\`: the namespace before a name, with its separator.
fn namespace_prefix(prefix: &str) -> bool {
    let Some(rest) = prefix.strip_suffix('\\') else {
        return false;
    };
    let rest = rest.strip_prefix('\\').unwrap_or(rest);
    rest.is_empty()
        || rest
            .split('\\')
            .all(|part| !part.is_empty() && part.chars().all(ident_char))
}

/// The edit that renames `old` to `new` where a reference's range holds `text`;
/// `None` when the range holds another name.
pub fn edit_at(range: Range, text: &str, old: &str, new: &str, encoding: &str) -> Option<TextEdit> {
    match name_at(text, old, encoding) {
        NameAt::Bare => Some(TextEdit {
            range,
            new_text: new.to_owned(),
        }),
        NameAt::Prefixed(units) => Some(TextEdit {
            range: Range {
                start: Position {
                    line: range.start.line,
                    character: range.start.character + units,
                },
                end: range.end,
            },
            new_text: new.to_owned(),
        }),
        NameAt::Other => None,
    }
}

/// A reference whose range holds another name: left as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub path: PathBuf,
    pub line: u64,
    pub text: String,
}

/// The edits of a rename built from references.
#[derive(Debug, Default)]
pub struct Plan {
    /// The files as they were read: the edits hold for these texts only.
    pub texts: BTreeMap<PathBuf, String>,
    pub edits: BTreeMap<PathBuf, Vec<TextEdit>>,
    pub left: Vec<Left>,
}

/// Whether `outer` holds `inner` whole: the declaration's range around its selection.
pub fn encloses(outer: Range, inner: Range) -> bool {
    let key = |p: Position| (p.line, p.character);
    key(outer.start) <= key(inner.start) && key(outer.end) >= key(inner.end)
}

/// One edit per location, in files below `root`; `read` gives a file's text. The
/// declaration, `selection` in `declaring`, must be among the locations.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    locations: &[Value],
    root: &Path,
    declaring: &Path,
    selection: Range,
    old: &str,
    new: &str,
    encoding: &str,
    read: impl Fn(&Path) -> Result<String, String>,
) -> Result<Plan, String> {
    let root = &crate::tools::canonical(root).unwrap_or_else(|_| root.to_path_buf());
    let mut plan = Plan::default();
    let mut declaration = false;
    let mut seen = BTreeSet::new();
    for location in locations {
        let uri = location
            .str_at("uri")
            .ok_or("a reference names no file; nothing was changed")?;
        let path = crate::lsp::decode_file_uri(uri)
            .ok_or_else(|| format!("{uri}: invalid file URI; nothing was changed"))?;
        let path = crate::tools::canonical(&path).unwrap_or(path);
        let fail = |reason: String| format!("{}: {reason}; nothing was changed", path.display());
        if crate::tools::inside_root(root, &path).is_none() {
            return Err(fail("outside the project root".into()));
        }
        let range = location
            .get("range")
            .and_then(crate::tools::lsp_range)
            .ok_or_else(|| fail("a reference has no range".into()))?;
        let stated = range;
        let key = (
            path.clone(),
            [
                range.start.line,
                range.start.character,
                range.end.line,
                range.end.character,
            ],
        );
        if !seen.insert(key) {
            continue;
        }
        if !plan.texts.contains_key(&path) {
            let text = read(&path).map_err(fail)?;
            plan.texts.insert(path.clone(), text);
        }
        // The edits are made in the text without its byte order mark, which a server may
        // count as the first character of the file.
        let whole = &plan.texts[&path];
        let text = whole.strip_prefix('\u{feff}').unwrap_or(whole);
        let marked = text.len() < whole.len() && range.start.line == 0 && range.end.line == 0;
        let holds = |range| {
            crate::edit::range_bytes(text, range, encoding)
                .is_ok_and(|(a, b)| name_at(&text[a..b], old, encoding) != NameAt::Other)
        };
        let range = match range.start.character.checked_sub(1) {
            Some(start) if marked && !holds(range) => {
                let mut without = range;
                without.start.character = start;
                without.end.character = range.end.character.saturating_sub(1);
                if holds(without) { without } else { range }
            }
            _ => range,
        };
        let (a, b) = crate::edit::range_bytes(text, range, encoding).map_err(fail)?;
        if path == declaring && (encloses(range, selection) || encloses(stated, selection)) {
            declaration = true;
        }
        match edit_at(range, &text[a..b], old, new, encoding) {
            Some(edit) => plan.edits.entry(path.clone()).or_default().push(edit),
            None => plan.left.push(Left {
                path,
                line: range.start.line + 1,
                text: text[a..b].chars().take(60).collect(),
            }),
        }
    }
    if !declaration {
        return Err(format!(
            "the declaration of {old} is not among the references (the server's index may be incomplete); nothing was changed"
        ));
    }
    Ok(plan)
}

/// The first of `symbols` whose name is `new`'s: the siblings of the renamed symbol.
pub fn collision<'a>(
    symbols: impl IntoIterator<Item = &'a Value>,
    new: &str,
    variable: bool,
) -> Option<&'a Value> {
    let new = new.trim_start_matches('$');
    symbols.into_iter().find(|symbol| {
        symbol
            .str_at("name")
            .is_some_and(|name| same_name(name.trim_start_matches('$'), new, variable))
    })
}

/// The first `workspace/symbol` answer that names `new` in `container`, as
/// Intelephense writes containers (`Ns\Class`, no leading backslash).
pub fn taken<'a>(
    items: &'a [Value],
    container: &str,
    new: &str,
    variable: bool,
) -> Option<&'a Value> {
    let new = new.trim_start_matches('$');
    items.iter().find(|item| {
        item.str_at("name")
            .is_some_and(|name| same_name(name.trim_start_matches('$'), new, variable))
            && item
                .str_at("containerName")
                .is_none_or(|c| c.eq_ignore_ascii_case(container))
    })
}

/// The member of `class` (a symbol with children) named `name`, compared as PHP does.
pub fn member<'a>(class: &'a Value, name: &str) -> Option<&'a Value> {
    class.get("children")?.as_array()?.iter().find(|m| {
        m.str_at("name")
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    })
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(at) = text[from..].find(word) {
        let at = from + at;
        let before = at == 0 || !ident_byte(bytes[at - 1]);
        let end = at + word.len();
        let after = end == bytes.len() || !ident_byte(bytes[end]);
        if before && after {
            return Some(at);
        }
        from = end;
    }
    None
}

/// A lexer's output for the clause after a class-like's name.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Keyword(String),
    Name(String),
    Other,
}

/// The words that end a list of parent names in a class-like's clause.
const CLAUSE_KEYWORDS: &[&str] = &[
    "extends",
    "implements",
    "final",
    "readonly",
    "const",
    "class",
    "interface",
    "trait",
    "enum",
    "new",
    "function",
    "static",
    "abstract",
];

/// The text after a class-like's name up to its body: keywords (`extends`,
/// `implements`), names (`B`, `\X\Y`, `int`), and one `Other` for everything
/// else, comments skipped. Each with its byte offset.
fn tokens(clause: &str) -> Vec<(usize, Token)> {
    let bytes = clause.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &clause[i..];
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if rest.starts_with("/*") {
            i = rest.find("*/").map_or(bytes.len(), |end| i + end + 2);
        } else if rest.starts_with("//") || (b == b'#' && !rest.starts_with("#[")) {
            i += rest.find(['\n', '\r']).unwrap_or(bytes.len());
        } else if b == b'\\' || ident_byte(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i] == b'\\' || ident_byte(bytes[i])) {
                i += 1;
            }
            let text = &clause[start..i];
            let token = if CLAUSE_KEYWORDS.contains(&text) {
                Token::Keyword(text.to_owned())
            } else {
                Token::Name(text.to_owned())
            };
            out.push((start, token));
        } else {
            out.push((i, Token::Other));
            i += 1;
        }
    }
    out
}

/// The names after `extends` and `implements` in `clause`, the text from a
/// class-like's name to its body, with their byte offsets in it.
pub fn declaration_parents(clause: &str) -> Vec<(String, usize)> {
    let tokens = tokens(clause);
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if let Token::Keyword(word) = &tokens[i].1
            && (word == "extends" || word == "implements")
        {
            i += 1;
            while let Some((offset, Token::Name(name))) = tokens.get(i) {
                out.push((name.clone(), *offset));
                i += 1;
                // A comma, and whatever follows it, separates the names.
                while tokens
                    .get(i)
                    .is_some_and(|(_, t)| matches!(t, Token::Other))
                {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The length of a heredoc or nowdoc at the start of `rest`, up to the end of its closing
/// word (which may be indented); all of `rest` when it is not closed.
fn heredoc(rest: &[u8]) -> Option<usize> {
    let blank = |b: &&u8| matches!(b, b' ' | b'\t');
    let open = rest.strip_prefix(b"<<<")?;
    let open = &open[open.iter().take_while(blank).count()..];
    let quoted = open.first().is_some_and(|b| matches!(b, b'\'' | b'"'));
    let open = &open[usize::from(quoted)..];
    let word = &open[..open.iter().take_while(|b| ident_byte(**b)).count()];
    if word.is_empty() || word[0].is_ascii_digit() {
        return None;
    }
    let mut at = rest.len() - open.len();
    while let Some(line) = rest[at..].iter().position(|b| matches!(b, b'\n' | b'\r')) {
        at += line + 1;
        let start = at + rest[at..].iter().take_while(blank).count();
        if rest[start..].starts_with(word)
            && !rest.get(start + word.len()).is_some_and(|b| ident_byte(*b))
        {
            return Some(start + word.len());
        }
    }
    Some(rest.len())
}

/// `text` with comments, the insides of strings and what stands outside of `<?php … ?>` as
/// spaces, byte for byte as long.
fn blanked(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let tag = |rest: &[u8]| rest.windows(2).position(|w| w == b"<?");
    // A piece of code without a tag is PHP.
    let mut outside = tag(bytes).is_some();
    while i < bytes.len() {
        let rest = &bytes[i..];
        if !outside && rest.starts_with(b"?>") {
            outside = true;
            i += 2;
            continue;
        }
        let end = if outside {
            outside = false;
            match tag(rest) {
                Some(0) => {
                    i += 2;
                    continue;
                }
                at => at.map_or(bytes.len(), |n| i + n + 2),
            }
        } else if let Some(length) = heredoc(rest) {
            i + length
        } else if rest.starts_with(b"/*") {
            rest.windows(2)
                .skip(2)
                .position(|w| w == b"*/")
                .map_or(bytes.len(), |n| i + n + 4)
        } else if rest.starts_with(b"//") || rest[0] == b'#' && !rest.starts_with(b"#[") {
            let line = rest
                .iter()
                .position(|b| matches!(b, b'\n' | b'\r'))
                .unwrap_or(rest.len());
            // `?>` ends PHP, and the comment with it.
            let php = rest[..line].windows(2).position(|w| w == b"?>");
            i + php.unwrap_or(line)
        } else if matches!(rest[0], b'\'' | b'"' | b'`') {
            let mut n = 1;
            while n < rest.len() && rest[n] != rest[0] {
                n += if rest[n] == b'\\' { 2 } else { 1 };
            }
            (i + n + 1).min(bytes.len())
        } else {
            i += 1;
            continue;
        };
        for b in &mut out[i..end] {
            if !matches!(b, b'\n' | b'\r') {
                *b = b' ';
            }
        }
        i = end;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// The name of the class, interface, trait or enum whose declaration names a parent at byte
/// `at` of `text` (`class D extends C`), over as many lines as it is written.
pub fn child_declaration(text: &str, at: usize) -> Option<String> {
    let code = blanked(text);
    let start = code[..at].rfind([';', '{', '}']).map_or(0, |p| p + 1);
    let end = code[at..]
        .find([';', '{', '}'])
        .map_or(code.len(), |p| at + p);
    let (head, column) = (&code[start..end], at - start);
    // The last keyword before the parent: an attribute or a tag may stand before it.
    let (at, keyword) = ["class", "interface", "trait", "enum"]
        .into_iter()
        .filter_map(|k| {
            let mut last = None;
            let mut from = 0;
            while let Some(p) = find_word(&head[from..column], k) {
                last = Some(from + p);
                from += p + k.len();
            }
            last.map(|p| (p, k))
        })
        .max_by_key(|(p, _)| *p)?;
    let trimmed = head[at + keyword.len()..].trim_start();
    let name_len = trimmed
        .find(|c: char| !(ident_char(c) || c == '\\'))
        .unwrap_or(trimmed.len());
    let name = &trimmed[..name_len];
    // `new class extends C` declares nothing that is named.
    if name_len == 0 || CLAUSE_KEYWORDS.contains(&name) {
        return None;
    }
    let clause_at = head.len() - trimmed.len() + name_len;
    declaration_parents(&head[clause_at..])
        .iter()
        .any(|(parent, offset)| {
            column >= clause_at + *offset && column < clause_at + offset + parent.len()
        })
        .then(|| name.to_owned())
}

/// The 1-based line where a class body's text declares `function name`, compared as
/// PHP compares method names: the check for a parent outside the project, whose
/// symbols the server does not give.
pub fn declares_method(body: &str, name: &str) -> Option<u64> {
    let lower = body.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = find_word(&lower[from..], &needle).map(|at| from + at) {
        let before = body[..at].trim_end().trim_end_matches('&').trim_end();
        if before.ends_with("function") {
            return Some(body[..at].matches('\n').count() as u64 + 1);
        }
        from = at + needle.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn pos(line: u64, character: u64) -> Position {
        Position { line, character }
    }
    fn range(line: u64, a: u64, b: u64) -> Range {
        Range {
            start: pos(line, a),
            end: pos(line, b),
        }
    }
    fn json(text: &str) -> Value {
        crate::json::parse(text).unwrap()
    }
    fn location(path: &Path, range: Range) -> Value {
        json(&format!(
            r#"{{"uri":"{}","range":{{"start":{{"line":{},"character":{}}},"end":{{"line":{},"character":{}}}}}}}"#,
            crate::lsp::uri(path),
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character
        ))
    }
    /// A directory under the system temp dir, removed when dropped.
    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("tocapu-php-{}-{}", std::process::id(), name));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn file(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            // macOS temp dirs live under a symlink; what the plan keys by is the real path.
            crate::tools::canonical(&path).unwrap()
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn new_names() {
        for good in ["foo", "_bar2", "Ünïcode", "x"] {
            assert!(check_new_name(good).is_ok(), "{good}");
        }
        assert_eq!(check_new_name(""), Err("the new name is empty".into()));
        assert!(check_new_name("1bad").unwrap_err().contains("must start"));
        assert!(
            check_new_name("a-b")
                .unwrap_err()
                .contains("letters, digits")
        );
        assert!(
            check_new_name("a b")
                .unwrap_err()
                .contains("letters, digits")
        );
        assert!(
            check_new_name("Class")
                .unwrap_err()
                .contains("reserved word")
        );
        assert!(
            check_new_name("STRING")
                .unwrap_err()
                .contains("reserved word")
        );
        assert!(
            check_new_name("__LINE__")
                .unwrap_err()
                .contains("starts with __")
        );
        assert!(
            check_new_name("__x")
                .unwrap_err()
                .contains("starts with __")
        );
        assert!(check_new_name("foobar").is_ok());
        assert!(magic("__construct") && magic("__callStatic"));
        assert!(!magic("construct") && !magic("__foo"));
    }

    #[test]
    fn names_at_a_range() {
        assert_eq!(name_at("Foo", "Foo", "utf-16"), NameAt::Bare);
        assert_eq!(name_at("$foo", "foo", "utf-16"), NameAt::Prefixed(1));
        assert_eq!(name_at("->foo", "foo", "utf-16"), NameAt::Prefixed(2));
        assert_eq!(
            name_at("App\\Sub\\Foo", "Foo", "utf-16"),
            NameAt::Prefixed(8)
        );
        assert_eq!(name_at("\\Foo", "Foo", "utf-16"), NameAt::Prefixed(1));
        assert_eq!(name_at("\\Foo", "Foo", "utf-16"), NameAt::Prefixed(1));
        assert_eq!(name_at("CNE", "Foo", "utf-16"), NameAt::Other);
        assert_eq!(
            name_at("userresponse", "UserResponse", "utf-16"),
            NameAt::Other
        );
        assert_eq!(name_at("$this->foo", "foo", "utf-16"), NameAt::Other);
        assert_eq!(name_at("Foo bar", "bar", "utf-16"), NameAt::Other);
        assert_eq!(name_at("a\nFoo", "Foo", "utf-16"), NameAt::Other);
        assert_eq!(name_at("Foo", "", "utf-16"), NameAt::Other);
        // A unit is a byte in utf-8 and a code unit in utf-16: `Ü` is two of each,
        // `😀` is four bytes and two units.
        assert_eq!(name_at("Ü\\Foo", "Foo", "utf-8"), NameAt::Prefixed(3));
        assert_eq!(name_at("Ü\\Foo", "Foo", "utf-16"), NameAt::Prefixed(2));
        assert_eq!(name_at("$😀foo", "foo", "utf-8"), NameAt::Other);
    }

    #[test]
    fn edits_keep_the_prefix() {
        let prefix = "App\\Http\\";
        let text = format!("{prefix}UserResponse");
        let edit = edit_at(
            range(3, 10, 10 + text.len() as u64),
            &text,
            "UserResponse",
            "New",
            "utf-16",
        )
        .unwrap();
        let units = crate::edit::width(prefix, "utf-16");
        assert_eq!(edit.range, range(3, 10 + units, 10 + text.len() as u64));
        assert_eq!(edit.new_text, "New");
        let edit = edit_at(range(0, 0, 4), "$foo", "foo", "bar", "utf-16").unwrap();
        assert_eq!(edit.range, range(0, 1, 4));
        assert_eq!(edit.new_text, "bar");
        assert!(edit_at(range(0, 0, 3), "CNE", "Foo", "New", "utf-16").is_none());
    }

    #[test]
    fn parents_of_a_declaration() {
        let names = |clause: &str| {
            declaration_parents(clause)
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(" extends BaseParser\n{"), ["BaseParser"]);
        assert_eq!(
            names(" extends \\App\\Base implements A, B {"),
            ["\\App\\Base", "A", "B"]
        );
        assert_eq!(
            names(" implements RateLimitInterface\n{"),
            ["RateLimitInterface"]
        );
        assert_eq!(names(" implements /* x */ A, // c\n B {"), ["A", "B"]);
        assert_eq!(names(": string implements HasColor {"), ["HasColor"]);
        assert_eq!(names(" extends /** doc */ \\X\\Y {"), ["\\X\\Y"]);
        assert!(names("\n{").is_empty());
        assert!(names("").is_empty());
        assert!(names(" extends readonly {").is_empty());
        let parents = declaration_parents(" implements A, Bcd {");
        assert_eq!(parents[0], ("A".to_owned(), 12));
        assert_eq!(parents[1], ("Bcd".to_owned(), 15));
        assert_eq!(
            declaration_parents(" implements A, Bcd {")[1].0,
            "Bcd".to_owned()
        );
    }

    #[test]
    fn children_naming_a_parent() {
        let line = "class FakeProfileController extends ProfileController";
        let at = line.len() - "ProfileController".len();
        assert_eq!(
            child_declaration(line, at).as_deref(),
            Some("FakeProfileController")
        );
        assert_eq!(
            child_declaration(line, at + 1).as_deref(),
            Some("FakeProfileController")
        );
        // The declared name itself, and a `use` line, declare no child of the parent.
        assert_eq!(child_declaration(line, 6), None);
        let at = |line: &str, parent: &str| line.rfind(parent).unwrap();
        for (line, parent, declared) in [
            ("final class D extends C {", "C", "D"),
            ("abstract class D extends C {", "C", "D"),
            ("interface I extends J, K {", "J", "I"),
            ("interface I extends J, K {", "K", "I"),
            ("enum E: string implements HasColor {", "HasColor", "E"),
            (
                "<?php\nfinal class D extends B implements\n    J,\n    K\n{",
                "J",
                "D",
            ),
            (
                "<?php\nfinal class D extends B implements\n    J,\n    K\n{",
                "K",
                "D",
            ),
            (
                "class D // a { ; class X\r\n  /* it's; */ extends\r\n  C\r\n{",
                "C",
                "D",
            ),
            (
                "$a = '; {';\n#[A('class X {')]\nclass D\n extends C {",
                "C",
                "D",
            ),
            (
                "class A { }\n/** The class of é. */\nclass D extends C {",
                "C",
                "D",
            ),
        ] {
            assert_eq!(
                child_declaration(line, at(line, parent)).as_deref(),
                Some(declared),
                "{line}"
            );
        }
        // The declared name is not a parent.
        assert_eq!(
            child_declaration(
                "final class D extends C {",
                at("final class D extends C {", "D")
            ),
            None
        );
        assert_eq!(child_declaration("interface I extends J, K {", 13), None);
        assert_eq!(child_declaration("use App\\Http\\UserResponse;", 4), None);
        assert_eq!(child_declaration("$x = Foo::class;", 6), None);
        assert_eq!(child_declaration("new class extends C {", 17), None);
        assert_eq!(child_declaration("trait T {", 6), None);
    }

    #[test]
    fn psr4_file_names() {
        assert!(file_carries_name(Path::new("/p/src/A/B/Foo.php"), "Foo"));
        assert!(file_carries_name(Path::new("/p/src/A/b/foo.php"), "Foo"));
        assert!(file_carries_name(Path::new("/p/Foo.inc"), "Foo"));
        assert!(!file_carries_name(Path::new("/p/src/A/B/FooZz.php"), "Foo"));
        assert!(!file_carries_name(Path::new("/p/src/A/B/Foo.php"), "Bar"));
        assert!(
            class_like("class")
                && class_like("interface")
                && class_like("enum")
                && class_like("module")
        );
        assert!(!class_like("method") && !class_like("field") && !class_like("file"));
    }

    #[test]
    fn declared_methods_by_text() {
        assert_eq!(
            declares_method("class A { public function &foo() {} }", "foo"),
            Some(1)
        );
        assert_eq!(
            declares_method("class A {\n function FOO() {} }", "foo"),
            Some(2)
        );
        assert_eq!(
            declares_method("class A {\n abstract function foo(); }", "foo"),
            Some(2)
        );
        assert_eq!(
            declares_method(
                "class A { public function foobar() {} // foo\n $foo = 1; }",
                "foo"
            ),
            None
        );
        assert_eq!(declares_method("class A {}", "foo"), None);
    }

    #[test]
    fn same_names_as_php_compares_them() {
        assert!(same_name("Foo", "foo", false));
        assert!(!same_name("Foo", "foo", true));
        assert!(same_name("foo", "foo", true));
        assert!(
            reserved("CLASS") && reserved("yield") && reserved("self") && !reserved("className")
        );
    }

    #[test]
    fn collisions_among_siblings_and_in_the_project() {
        let tree = json(
            r#"[
            {"name":"Ns","kind":3,"children":[
              {"name":"Foo","kind":5,"children":[
                {"name":"bar","kind":6,"selectionRange":{"start":{"line":3,"character":20}}},
                {"name":"$baz","kind":7,"selectionRange":{"start":{"line":4,"character":11}}}
              ]},
              {"name":"Qux","kind":5,"selectionRange":{"start":{"line":9,"character":6}}}
            ]}
          ]"#,
        );
        let ns = &tree.as_array().unwrap()[0];
        let class = &ns.get("children").unwrap().as_array().unwrap()[0];
        let members = class.get("children").unwrap().as_array().unwrap();
        assert!(collision(members.iter(), "BAR", false).is_some());
        assert!(collision(members.iter(), "qux", false).is_none());
        assert!(collision(members.iter(), "$baz", false).is_some());
        assert!(collision(members.iter(), "BAZ", true).is_none());
        assert!(collision(members.iter(), "baz", true).is_some());
        let items = json(
            r#"[
            {"name":"Qux","kind":5,"containerName":"Ns","location":{"uri":"file:///p/src/Qux.php"}},
            {"name":"qux","kind":5,"containerName":"Other","location":{"uri":"file:///p/Other/Qux.php"}},
            {"name":"Quxish","kind":5,"containerName":"Ns"}
          ]"#,
        );
        let hit = taken(items.as_array().unwrap(), "Ns", "qux", false).unwrap();
        assert_eq!(hit.str_at("containerName"), Some("Ns"));
        assert!(taken(items.as_array().unwrap(), "Elsewhere", "qux", false).is_none());
        assert!(taken(items.as_array().unwrap(), "Ns", "quxish", true).is_none());
        assert_eq!(
            member(class, "BAR").and_then(|m| m.str_at("name")),
            Some("bar")
        );
        assert!(member(class, "baz").is_none());
        assert!(member(ns, "bar").is_none());
    }

    #[test]
    fn plans_one_edit_per_location() {
        let dir = Dir::new("plan");
        let a = dir.file(
            "src/a.php",
            "class Foo {}\n$x = new \\App\\Foo();\n$y = new Alias();\n",
        );
        let b = dir.file(
            "src/b.php",
            "use App\\Foo;\nnew Foo();\n$z = new Alias();\n",
        );
        let selection = range(0, 6, 9);
        let locations = vec![
            location(&a, selection),
            location(&a, range(1, 9, 17)),
            location(&b, range(0, 4, 11)),
            location(&b, range(1, 4, 7)),
            // A range holding another name: left alone.
            location(&b, range(2, 9, 14)),
            // The same location twice: one edit.
            location(&a, selection),
        ];
        let read = |path: &Path| std::fs::read_to_string(path).map_err(|e| e.to_string());
        let made = plan(
            &locations, &dir.0, &a, selection, "Foo", "FooZz", "utf-16", read,
        )
        .unwrap();
        assert_eq!(made.edits.values().map(Vec::len).sum::<usize>(), 4);
        assert_eq!(made.edits[&a].len(), 2);
        assert_eq!(made.edits[&b].len(), 2);
        // `App\Foo`: the last segment only.
        assert_eq!(made.edits[&b][0].range, range(0, 8, 11));
        assert_eq!(made.edits[&a][1].range, range(1, 14, 17));
        assert!(made.edits.values().flatten().all(|e| e.new_text == "FooZz"));
        assert_eq!(made.left.len(), 1);
        assert_eq!(
            (
                made.left[0].path.clone(),
                made.left[0].line,
                made.left[0].text.clone()
            ),
            (b.clone(), 3, "Alias".to_owned())
        );
        // Without the declaration among the locations nothing is planned.
        let without: Vec<Value> = locations
            .iter()
            .filter(|l| **l != locations[0])
            .cloned()
            .collect();
        let err = plan(
            &without, &dir.0, &a, selection, "Foo", "FooZz", "utf-16", read,
        )
        .unwrap_err();
        assert!(
            err.contains("declaration of Foo is not among the references"),
            "{err}"
        );
        // A reference outside the project root is refused.
        let outside = Dir::new("plan-outside");
        let c = outside.file("c.php", "Foo\n");
        let err = plan(
            &[location(&a, selection), location(&c, range(0, 0, 3))],
            &dir.0,
            &a,
            selection,
            "Foo",
            "FooZz",
            "utf-16",
            read,
        )
        .unwrap_err();
        assert!(err.contains("outside the project root"), "{err}");
        // A range that does not fit its file is refused.
        let err = plan(
            &[location(&a, selection), location(&b, range(9, 0, 3))],
            &dir.0,
            &a,
            selection,
            "Foo",
            "FooZz",
            "utf-16",
            read,
        )
        .unwrap_err();
        assert!(err.contains("position outside file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_to_the_file_it_names() {
        let dir = Dir::new("plan-links");
        let a = dir.file("src/a.php", "<?php class Foo {}\n");
        let inside = dir.file("lib/b.php", "<?php new Foo();\n");
        let elsewhere = Dir::new("plan-links-outside");
        let outside = elsewhere.file("c.php", "<?php new Foo();\n");
        let link = dir.0.join("src/link.php");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        let escape = dir.0.join("src/escape.php");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        let root = crate::tools::canonical(&dir.0).unwrap();
        let read = |path: &Path| crate::tools::project_text(&root, path);
        // A link to a file of the project: the edit lands in the file, keyed by what it is.
        let made = plan(
            &[
                location(&link, range(0, 10, 13)),
                location(&a, range(0, 12, 15)),
            ],
            &dir.0,
            &a,
            range(0, 12, 15),
            "Foo",
            "FooZz",
            "utf-16",
            read,
        )
        .unwrap();
        assert_eq!(made.edits.len(), 2);
        assert_eq!(made.edits[&inside].len(), 1);
        assert!(!made.edits.contains_key(&link));
        // A link out of the project: the file it names is outside the root, nothing changes.
        let why = plan(
            &[location(&escape, range(0, 10, 13))],
            &dir.0,
            &a,
            range(0, 12, 15),
            "Foo",
            "FooZz",
            "utf-16",
            read,
        )
        .unwrap_err();
        assert!(why.contains("outside the project root"), "{why}");
        assert!(why.contains("nothing was changed"), "{why}");
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "<?php new Foo();\n"
        );
    }

    #[test]
    fn files_that_move_with_their_class() {
        let d = Dir::new("moved-file");
        let file = d.file("src/UserResponse.php", "<?php class UserResponse {}\n");
        // The stem is the class's name: the file is renamed with it, same folder, same
        // extension, whatever the case of the old name.
        assert_eq!(
            moved_file(&file, "UserResponse", "UserResponseZz").unwrap(),
            Some(file.with_file_name("UserResponseZz.php"))
        );
        assert_eq!(
            moved_file(&file, "userresponse", "Other").unwrap(),
            Some(file.with_file_name("Other.php"))
        );
        // Another case of the same name: a rename of the case only, on every file system.
        assert_eq!(
            moved_file(&file, "UserResponse", "userresponse").unwrap(),
            Some(file.with_file_name("userresponse.php"))
        );
        // A file not named after the class keeps its name.
        assert_eq!(moved_file(&file, "SomethingElse", "Other").unwrap(), None);
        // A file of the new name exists already: refused, the same file under another case
        // is not that.
        let _other = d.file("src/Other.php", "<?php class Other {}\n");
        let why = moved_file(&file, "UserResponse", "Other").unwrap_err();
        assert!(why.contains("Other.php") && why.contains("exists"), "{why}");
        assert!(
            moved_file(&file, "UserResponse", "other")
                .unwrap_err()
                .contains("exists")
        );
        // A link of the new name, even a dangling one, is a file that exists: refused, so that
        // the rename never replaces a link (unix).
        #[cfg(unix)]
        {
            std::fs::remove_file(d.0.join("src/Other.php")).unwrap();
            std::os::unix::fs::symlink(d.0.join("nowhere.php"), d.0.join("src/Other.php")).unwrap();
            let why = moved_file(&file, "UserResponse", "Other").unwrap_err();
            assert!(why.contains("Other.php") && why.contains("exists"), "{why}");
            std::fs::remove_file(d.0.join("src/Other.php")).unwrap();
            // A link to the very file is that file under another name: the rename goes
            // ahead and replaces the link.
            std::os::unix::fs::symlink(&file, d.0.join("src/Other.php")).unwrap();
            assert_eq!(
                moved_file(&file, "UserResponse", "Other").unwrap(),
                Some(file.with_file_name("Other.php"))
            );
            std::fs::remove_file(d.0.join("src/Other.php")).unwrap();
        }
        // A read-only folder: the file could not be renamed there.
        let folder = d.0.join("ro");
        std::fs::create_dir_all(&folder).unwrap();
        let locked = d.file("ro/Locked.php", "<?php class Locked {}\n");
        let before = std::fs::metadata(&folder).unwrap().permissions();
        let mut read_only = before.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&folder, read_only).unwrap();
        let why = moved_file(&locked, "Locked", "LockedZz").unwrap_err();
        std::fs::set_permissions(&folder, before).unwrap();
        assert!(why.contains("read-only"), "{why}");
    }

    #[test]
    fn lines_that_may_use_a_member() {
        let names = |line: &str, old: &str, member: &str| -> Vec<String> {
            possible_uses(line, old, member)
                .into_iter()
                .map(|at| {
                    line[at..]
                        .chars()
                        .take(old.len())
                        .collect::<String>()
                        .to_ascii_lowercase()
                })
                .collect()
        };
        // A method: `->old(`, `?->old(`, `::old(`, with whitespace, without case.
        for line in [
            "$parserResult = $parser->parse($data);",
            "$x?->parse(1);",
            "Foo::parse($a);",
            "self::parse ($b);",
            "parent::PARSE($c);",
            "$this -> parse($d);",
        ] {
            assert_eq!(names(line, "parse", "method"), vec!["parse"], "{line}");
        }
        // A callable: `[$x, 'old']`, `array($this, "old")`, `'callback' => 'old'`.
        for line in [
            "$cb = [$this, 'parse'];",
            "$cb = array($x, 'parse');",
            "call_user_func([$x,'parse']);",
            "'callback' => \"parse\",",
        ] {
            assert_eq!(names(line, "parse", "method"), vec!["parse"], "{line}");
        }
        // Not a method use: another member, a property, a bare word, a string on its own.
        for line in [
            "$x->parseX(1);",
            "$x->parsed(1);",
            "$parse->x(1);",
            "$x->parse;",
            "$this->parse",
            "'parse'",
            "echo 'parse';",
            "$x->parse . '('",
        ] {
            assert!(possible_uses(line, "parse", "method").is_empty(), "{line}");
        }
        // Two uses on one line.
        assert_eq!(
            possible_uses("$a->parse($b->parse(1));", "parse", "method").len(),
            2
        );
        // A property: `->old`, `::$old`, with its case; a method of the same name is not.
        for line in [
            "$this->name = 1;",
            "self::$name;",
            "$x?->name;",
            "static:: $name;",
        ] {
            assert_eq!(names(line, "name", "field"), vec!["name"], "{line}");
        }
        for line in [
            "$x->name();",
            "Foo::name;",
            "$x->Name;",
            "$x->$name;",
            "Foo::$NAME",
        ] {
            assert!(possible_uses(line, "name", "field").is_empty(), "{line}");
        }
        // A constant: `::old` without case; a method of the same name is not.
        for line in ["Foo::PARSER;", "self::parser;", "$x = static::PARSER + 1;"] {
            let found = possible_uses(line, "PARSER", "constant");
            assert_eq!(found.len(), 1, "{line}");
            assert!(
                line[found[0]..].to_ascii_lowercase().starts_with("parser"),
                "{line}"
            );
        }
        for line in ["Foo::PARSER();", "$x->PARSER;", "$x->PARSER();"] {
            assert!(
                possible_uses(line, "PARSER", "constant").is_empty(),
                "{line}"
            );
        }
        // Comment lines are not uses (the scan leaves them to the other remaining names).
        for line in [
            "// $x->parse(1);",
            "# parse",
            "/* $x->parse(1)",
            " * $x->parse(1)",
        ] {
            assert!(comment_line(line), "{line}");
        }
        assert!(!comment_line("$x->parse(1); // parse"));
        // Other kinds are not looked for.
        assert!(possible_uses("$x->parse(1);", "parse", "variable").is_empty());
    }

    #[test]
    fn file_names_in_lines() {
        let name = "UserResponse.php";
        for line in [
            "require __DIR__ . '/UserResponse.php';",
            "\"App\\\\Exception\\\\UserResponse.php\": \"src/Exception/UserResponse.php\"",
            "  - UserResponse.php",
            "userresponse.php",
            "include(dirname(__FILE__).'/UserResponse.php?x=1');",
        ] {
            assert!(holds_file_name(line, name), "{line}");
        }
        for line in [
            "XUserResponse.php",
            "UserResponse.php5",
            "UserResponse",
            "_UserResponse.php",
            "UserResponse.php.bak",
        ] {
            assert!(!holds_file_name(line, name), "{line}");
        }
    }

    #[test]
    fn children_behind_a_heredoc_or_html() {
        for text in [
            "<?php\n$a = <<<EOT\nit's {$x}\n  EOT;\nclass D extends C {}\n",
            "<?php\n$a = <<<'EOT'\nit's\nEOTX\nEOT;\nclass D extends C {}\n",
            "<?php\nf(<<<\"A\"\n\"\nA, 1);\nclass D extends C {}\n",
            "<p>it's</p>\n<?php class D extends C {}\n",
            "<?php f(); ?>\nit's\n<?php class D extends C {}\n",
            "<?php $a = 1 << 2; $b = `ls '`; class D extends C {}\n",
        ] {
            let at = text.rfind("C {").unwrap();
            assert_eq!(child_declaration(text, at).as_deref(), Some("D"), "{text}");
        }
        let text = "<?php\n$a = <<<EOT\nclass D extends C {\nEOT;\n";
        assert_eq!(child_declaration(text, text.rfind("C {").unwrap()), None);
    }

    /// The first line of a file with a byte order mark, by a server that counts the mark
    /// and by one that does not.
    #[test]
    fn a_byte_order_mark_shifts_no_edit() {
        let dir = std::env::temp_dir().join(format!("tocapu-bom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = crate::tools::canonical(&dir).unwrap().join("a.php");
        let line = "<?php function old() {} old();";
        std::fs::write(&file, format!("\u{feff}{line}\n")).unwrap();
        let position = |character: u64| Position { line: 0, character };
        for counted in [0, 1] {
            let locations: Vec<Value> = [15u64, 24]
                .iter()
                .map(|n| {
                    let (n, end) = (n + counted, n + counted + 3);
                    crate::json::parse(&format!(
                        r#"{{"uri": "{}", "range": {{"start": {{"line": 0, "character": {n}}}, "end": {{"line": 0, "character": {end}}}}}}}"#,
                        crate::lsp::uri(&file)
                    ))
                    .unwrap()
                })
                .collect();
            let plan = plan(
                &locations,
                file.parent().unwrap(),
                &file,
                Range {
                    start: position(15),
                    end: position(18),
                },
                "old",
                "new",
                "utf-16",
                |p| std::fs::read_to_string(p).map_err(|e| e.to_string()),
            )
            .unwrap();
            let edited = crate::edit::apply_text_edits(line, &plan.edits[&file], "utf-16");
            assert_eq!(edited.unwrap(), "<?php function new() {} new();");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

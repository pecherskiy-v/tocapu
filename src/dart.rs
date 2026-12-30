//! Dart: what the analysis server would run of a project, the plugins its options name.
//!
//! The server (3.14, measured) has no switch to do without plugins: a `plugins:` section
//! (top level, the new system) or an `analyzer: plugins:` one (legacy, deprecated) in the
//! nearest `analysis_options.yaml`, directly or through `include:`, makes it start each
//! plugin's isolate when the workspace opens, after `dart pub upgrade` fetched the plugin
//! from pub.dev or git when the entry is not a path. The server looks for the file from
//! the root of every folder it walks: all of them below the workspace but hidden ones,
//! through links to folders too (measured). So tocapu reads the options files the server
//! applies to the files under the project root: the nearest one from the root upward, up to
//! the top of the file system (the server looks there, measured), and every one below the
//! root. `lang::locate` refuses the project unless `dart.use_project_plugins = true` (DESIGN
//! §6.4). The files are not parsed: a `plugins` key in whatever form, and an `include` in
//! another than the two plain forms, count as a declaration (`check`): better a refusal
//! than a plugin.

use crate::json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const OPTIONS: &str = "analysis_options.yaml";
/// Includes followed from one file to the next.
const INCLUDE_DEPTH: usize = 10;
/// Files read for one options file. Links can give one file any number of paths.
const INCLUDE_FILES: usize = 1000;
/// How long a new options file can go unnoticed while the server runs.
const WALK_KEPT: Duration = Duration::from_secs(5);

/// Why the Dart server is not run in `root`: a plugin the project names, and no word of the
/// user's. Asked before the start.
pub fn refusal(root: &Path, home: &Path) -> Option<String> {
    refused(root, home, below)
}
/// The same for a server that runs, before every request. The options files known are read
/// each time; the walk through all folders, which finds new ones, is made again after 20
/// times as long as it took, `WALK_KEPT` at most: it is seconds in a project with a link to
/// a large folder.
/// (The server itself starts a new plugin at once; this check only ends it afterwards.)
pub fn refusal_again(root: &Path, home: &Path) -> Option<String> {
    type Known = HashMap<PathBuf, (Instant, Duration, Vec<PathBuf>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    refused(root, home, |root| {
        let before = known().as_ref().and_then(|k| k.get(root).cloned());
        if let Some((at, took, files)) = before
            && at.elapsed() < (took * 20).min(WALK_KEPT)
        {
            return files;
        }
        let start = Instant::now();
        let files = below(root);
        known().get_or_insert_default().insert(
            root.to_path_buf(),
            (Instant::now(), start.elapsed(), files.clone()),
        );
        files
    })
}
fn refused(root: &Path, home: &Path, below: impl Fn(&Path) -> Vec<PathBuf>) -> Option<String> {
    if crate::lang::config_flag(home, "dart.use_project_plugins") == Some(true) {
        return None;
    }
    let found = declared_in(root, below)?;
    Some(format!(
        "{} names {}, and the Dart analysis server would run it; nothing is started. For projects you trust, write `dart.use_project_plugins = true` in {}",
        found.file.display(),
        found.what,
        home.join("config").display()
    ))
}

/// A plugin declaration: the file that makes it, and what it names.
#[derive(Debug, PartialEq, Eq)]
pub struct Declaration {
    pub file: PathBuf,
    pub what: String,
}

/// The first plugin the options files that apply to the files under `root` name, if any:
/// the nearest one from the root upward (the server looks up to the top of the file
/// system, measured), then every one below the root. A file in a folder without one takes
/// the nearest above it, which is in the list already.
#[cfg(test)]
pub fn declared(root: &Path) -> Option<Declaration> {
    declared_in(root, below)
}
fn declared_in(root: &Path, below: impl Fn(&Path) -> Vec<PathBuf>) -> Option<Declaration> {
    let top = root.ancestors().last().unwrap_or(root).to_path_buf();
    // A folder of that name is no options file, and the server looks on above it.
    let above = root.ancestors().map(|dir| dir.join(OPTIONS)).find(|file| {
        file.symlink_metadata().is_ok() && !std::fs::metadata(file).is_ok_and(|meta| meta.is_dir())
    });
    // What was read for one options file says nothing for the next: an include leads where
    // the package list nearest to the first file of the chain says.
    let from = |file: &Path| file.parent().unwrap_or(root).to_path_buf();
    let read = |file: &Path| declares(&from(file), file, &top, &mut BTreeSet::new(), 0);
    above
        .and_then(|file| read(&file))
        .or_else(|| below(root).iter().find_map(|file| read(file)))
}

/// Every folder below `root` that has an options file, in a stable order. Hidden folders
/// (`.dart_tool`, `.git`) are not walked into: the server does not look into them, neither
/// when the workspace opens nor when a file there is opened (measured, 3.14). Output,
/// dependencies and links are: the server walks `build`, `Pods`, `node_modules` and a
/// link to a folder, and starts what they name. A link is followed once: a cycle ends
/// there, and the walk is finite.
fn below(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    seen.insert(crate::tools::canonical(root).unwrap_or_else(|_| root.to_path_buf()));
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let is_dir = if kind.is_symlink() {
                // What the link points to, once: `metadata` follows it without opening it.
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.is_dir() => {
                        crate::tools::canonical(&path).is_ok_and(|real| seen.insert(real))
                    }
                    _ => false,
                }
            } else {
                kind.is_dir()
            };
            if !is_dir || entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if path.join(OPTIONS).symlink_metadata().is_ok() {
                out.push(path.join(OPTIONS));
            }
            stack.push(path);
        }
    }
    out.sort();
    out
}

/// What `file` names, following its `include:` lines. `from` is the folder the chain of
/// includes started in (`resolve_include`). `top` is what `project_text` reads below: the
/// top of the file system, since the server looks that far up.
fn declares(
    from: &Path,
    file: &Path,
    top: &Path,
    seen: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> Option<Declaration> {
    let real = crate::tools::canonical(file).unwrap_or_else(|_| file.to_path_buf());
    if depth > INCLUDE_DEPTH {
        return Some(Declaration {
            file: real,
            what: "plugins, or none: more includes than tocapu follows".to_owned(),
        });
    }
    // By the path it is reached with, which the relative includes in it start from.
    if !seen.insert(file.to_path_buf()) {
        return None;
    }
    if seen.len() > INCLUDE_FILES {
        return Some(Declaration {
            file: real,
            what: "plugins, or none: more includes than tocapu follows".to_owned(),
        });
    }
    // A folder of that name is not an options file; a link to one is read as the server
    // does (through `metadata`), and refused by `project_text` below.
    if std::fs::metadata(file).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let text = match crate::tools::project_text(top, file) {
        Ok(text) => text,
        // The server reads it all the same, link or size notwithstanding.
        Err(why) => {
            return Some(Declaration {
                file: real,
                what: format!("plugins, or none: {why}"),
            });
        }
    };
    let includes = match check(&text) {
        Ok(includes) => includes,
        Err(what) => return Some(Declaration { file: real, what }),
    };
    for uri in includes {
        match resolve_include(file, top, from, &uri) {
            // The server cannot read it either.
            None => {}
            Some(Target::Unknown(why)) => {
                return Some(Declaration {
                    file: real,
                    what: format!("plugins, or none: an include tocapu cannot follow ({why})"),
                });
            }
            Some(Target::File(target)) => {
                if target.symlink_metadata().is_err() {
                    continue;
                }
                if let Some(found) = declares(from, &target, top, seen, depth + 1) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// An `include:` target: a file, or one tocapu cannot interpret, which counts as a
/// declaration (the server could read what tocapu cannot name).
enum Target {
    File(PathBuf),
    Unknown(String),
}

/// Where an `include:` of `file` points: a relative path, a `file:` URI, or
/// `package:<name>/<path>` through the package list nearest to `from`, each as the server
/// resolves it: a relative path from the file that includes, a `package:` URI with the
/// package list of the context, which is the one nearest to the folder the chain started
/// in, wherever the file that includes lies (a file of the pub cache included by the
/// project includes on with the project's packages). `None` when the target cannot be
/// found: the server cannot read it either.
fn resolve_include(file: &Path, top: &Path, from: &Path, uri: &str) -> Option<Target> {
    let dir = file.parent()?;
    if let Some(rest) = uri.strip_prefix("file:") {
        return file_uri_path(rest).map_or_else(
            |why| Some(Target::Unknown(format!("a file: URI that is {why}"))),
            |path| Some(Target::File(path)),
        );
    }
    // The server resolves the rest as a URI reference (a `package:` one through the
    // package list, escapes decoded): `%`, `?` and `#` and an escape are read by its
    // rules, not guessed at here.
    if uri.contains(['\\', '%', '?', '#']) {
        return Some(Target::Unknown(
            "one with `%`, `?`, `#` or an escape, which tocapu cannot resolve".to_owned(),
        ));
    }
    if let Some(rest) = uri.strip_prefix("package:") {
        // A URI is made normal before the package is read off it: `package:a/../b/x` is in `b`.
        if rest.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Some(Target::Unknown(
                "a `package:` one with an empty, `.` or `..` part".to_owned(),
            ));
        }
        let (name, tail) = rest.split_once('/')?;
        let config = from.ancestors().find_map(|d| {
            d.join(".dart_tool/package_config.json")
                .symlink_metadata()
                .ok()
                .map(|_| d.join(".dart_tool/package_config.json"))
        })?;
        // The package list is pub's, not the project's: read as it is, but as a regular
        // file of at most 8 MB (a link to /dev/zero would never end).
        let text = match crate::tools::project_text(top, &config) {
            Ok(text) => text,
            Err(why) => return Some(Target::Unknown(why)),
        };
        // What is not as pub writes it, the server may read in another way: not guessed at.
        let odd = |what: &str| Some(Target::Unknown(format!("a package list that {what}")));
        let Ok(json) = crate::json::parse(&text) else {
            return odd("is not JSON");
        };
        // `get` takes the first of two keys, Dart the last.
        let twice = |value: &Value| {
            let Value::Obj(members) = value else {
                return false;
            };
            let mut seen = std::collections::BTreeSet::new();
            !members.iter().all(|(key, _)| seen.insert(key))
        };
        if twice(&json) {
            return odd("names a key twice");
        }
        let Some(packages) = json.get("packages").and_then(Value::as_array) else {
            return odd("has no list of packages");
        };
        if packages.iter().any(twice) {
            return odd("names a key twice");
        }
        for package in packages {
            // An entry without what it needs is skipped: the search goes on.
            let Some(entry) = package.get("name").and_then(Value::as_str) else {
                continue;
            };
            if entry != name {
                continue;
            }
            let Some(root_uri) = package.get("rootUri").and_then(Value::as_str) else {
                continue;
            };
            // As pub writes it, relative to the list's own folder.
            let base = config.parent()?;
            let root = match root_uri.strip_prefix("file:") {
                Some(rest) => match file_uri_path(rest) {
                    Ok(path) => path,
                    Err(why) => {
                        return Some(Target::Unknown(format!(
                            "a package root in the package list is {why}"
                        )));
                    }
                },
                // Relative, `..` included, as pub writes it. Its escapes would be decoded.
                None if scheme_of(root_uri).is_some()
                    || root_uri.starts_with('/')
                    || Path::new(root_uri).is_absolute()
                    // In a URI `a//../b` is `a/b`, in a path `b`.
                    || root_uri.contains("//")
                    || root_uri.contains(['\\', '%', '?', '#']) =>
                {
                    return Some(Target::Unknown(
                        "a package root in the package list is not a path tocapu reads".to_owned(),
                    ));
                }
                None => join_uri(base, root_uri),
            };
            // `package:name/x` lies below `packageUri` (pub writes `lib/`), a path relative
            // to the package's root; without it, below the root itself.
            let lib = match package.get("packageUri") {
                None => "",
                Some(Value::Str(lib))
                    if scheme_of(lib).is_none()
                        && !lib.starts_with('/')
                        && !lib.contains("//")
                        && !lib.contains(['\\', '%', '?', '#'])
                        && !lib.split('/').any(|part| part == "..") =>
                {
                    lib
                }
                Some(_) => {
                    return Some(Target::Unknown(
                        "a `packageUri` in the package list is not a path tocapu reads".to_owned(),
                    ));
                }
            };
            return Some(Target::File(join_uri(&join_uri(&root, lib), tail)));
        }
        return None;
    }
    if let Some(scheme) = scheme_of(uri) {
        return Some(Target::Unknown(format!("one with the scheme `{scheme}:`")));
    }
    // `//x/y` names a host, and `..` after an empty part takes that part away.
    if uri.contains("//") {
        return Some(Target::Unknown("one with an empty part".to_owned()));
    }
    if Path::new(uri).is_absolute() {
        if uri.split('/').any(|part| part == "." || part == "..") {
            return Some(Target::Unknown(
                "an absolute path with `.` or `..` in it".to_owned(),
            ));
        }
        return Some(Target::File(PathBuf::from(uri)));
    }
    Some(Target::File(join_uri(dir, uri)))
}

/// The scheme of a URI reference, if it has one: a letter and then letters, digits, `+`,
/// `.` and `-`, up to a colon. On Windows a drive letter is not one.
fn scheme_of(uri: &str) -> Option<&str> {
    let (scheme, rest) = uri.split_once(':')?;
    if scheme.is_empty() || !scheme.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    if cfg!(windows) && scheme.len() == 1 && rest.starts_with(['/', '\\']) {
        return None;
    }
    scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        .then_some(scheme)
}

/// The path of a `file:` URI, as the server reads it: `file:///abs/path` on unix,
/// `file:///C:/path` on Windows, `file:/abs/path` with one slash too; percent-escapes
/// decoded. `Err` says what is not interpreted: a host, a relative path, escapes that are
/// not well formed, and `.` or `..` segments, which a file system resolves through links
/// and a URI does not.
fn file_uri_path(rest: &str) -> Result<PathBuf, String> {
    let path = match rest.strip_prefix("//") {
        Some(after) => {
            let (authority, path) = after
                .split_once('/')
                .ok_or_else(|| "a file: URI without a path".to_owned())?;
            if !authority.is_empty() {
                return Err("a file: URI with a host".to_owned());
            }
            format!("/{path}")
        }
        None => rest.to_owned(),
    };
    if !path.starts_with('/') {
        return Err("a file: URI with a relative path".to_owned());
    }
    if path.contains(['?', '#']) {
        return Err("a file: URI with a query or a fragment".to_owned());
    }
    let path = percent_decode(&path)?;
    if path.contains("//") {
        return Err("a file: URI with an empty part".to_owned());
    }
    if path.split('/').any(|part| part == "." || part == "..") {
        return Err("a file: URI with `.` or `..` in it".to_owned());
    }
    Ok(if cfg!(windows) {
        PathBuf::from(path.trim_start_matches('/'))
    } else {
        PathBuf::from(path)
    })
}

/// Percent-escapes decoded, as the path of a URI is: `%20` a space. `Err` when they are
/// not well formed or not UTF-8.
fn percent_decode(text: &str) -> Result<String, String> {
    if !text.contains('%') {
        return Ok(text.to_owned());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .filter(|hex| hex.iter().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| "with a percent-escape that is not two hex digits".to_owned())?;
            out.push(u8::from_str_radix(std::str::from_utf8(hex).unwrap(), 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "with percent-escapes that are not UTF-8".to_owned())
}

/// A relative URI reference joined to a folder as the server resolves it: `.` and `..`
/// segments are taken out of the text, not left to the file system, which would go
/// through a link in the base path where a URI does not.
fn join_uri(base: &Path, reference: &str) -> PathBuf {
    let mut parts: Vec<Component> = base.components().collect();
    for segment in reference.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(Component::Normal(std::ffi::OsStr::new(other))),
        }
    }
    parts.iter().collect()
}

/// The blanks YAML has within a line.
const BLANK: [char; 2] = [' ', '\t'];

/// One `include:` value: a plain scalar of the characters a path or a URI is written with,
/// or such a one in quotes; `None` for anything else.
fn uri(text: &str) -> Option<String> {
    let inner = ['"', '\'']
        .iter()
        .find_map(|q| text.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(text);
    (inner.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '_'))
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:@+%?#~-".contains(c))
        && !inner.ends_with(':'))
    .then(|| inner.to_owned())
}

/// The offsets just past `word` in `text`, where it is not joined to letters, digits or
/// underscores.
fn words<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word)
        .filter(move |(i, _)| {
            !text[..*i].ends_with(name) && !text[i + word.len()..].starts_with(name)
        })
        .map(move |(i, _)| i + word.len())
}

/// A line up to its comment, and what in the comment could be code after all: a `#` in a
/// quoted text that goes on from the line before starts no comment, but then the quote
/// closes behind it, so that is the part from the first quote on.
fn split_comment(line: &str) -> (&str, &str) {
    let at = line
        .match_indices('#')
        .map(|(i, _)| i)
        .find(|i| *i == 0 || line[..*i].ends_with(BLANK))
        .unwrap_or(line.len());
    let (code, comment) = line.split_at(at);
    let quote = comment.find(['"', '\'']).unwrap_or(comment.len());
    (code, &comment[quote..])
}

/// Whether a line is a plain key of the top level, `linter:` or `linter: …`.
fn starts_a_key(code: &str) -> bool {
    code.split_once(':').is_some_and(|(key, rest)| {
        !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            && !key.starts_with('-')
            && (rest.is_empty() || rest.starts_with(BLANK))
    })
}

/// Whether `text` has a YAML anchor, which could carry a key's name to another place.
fn has_anchor(text: &str) -> bool {
    text.match_indices('&').any(|(i, _)| {
        !text[..i].ends_with(|c: char| c.is_ascii_alphanumeric())
            && text[i + 1..].starts_with(|c: char| !BLANK.contains(&c))
    })
}

/// The includes of an options file, or why the file counts as one with plugins.
///
/// This is no YAML parser: one that reads a line otherwise than the server does would let a
/// plugin through. A key the server acts on has its name in the text of one line, as
/// escapes, anchors and explicit keys are refused. So the word `plugins` outside a comment
/// means refuse, and the word `include` is allowed only as `include: <uri>` at the start of
/// a line, or as `include:` with a list of `- <uri>` below it. A path (`plugins/**`) is
/// neither.
fn check(text: &str) -> Result<Vec<String>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains(['\\', '\u{feff}', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Err(
            "plugins, or none: there is a `\\` or an unusual character, which tocapu does not read"
                .to_owned(),
        );
    }
    let mut found = Vec::new();
    // What the include above still allows: the items of its list, all at the indentation of
    // the first, or the next key.
    let mut after_include = false;
    let mut list = false;
    let mut indent: Option<&str> = None;
    let text = text.replace("\r\n", "\n");
    for (n, line) in text.split(['\n', '\r']).enumerate() {
        let unclear = |what: &str| {
            Err(format!(
                "plugins, or none: line {} has {what}, which tocapu does not read",
                n + 1
            ))
        };
        let (code, doubtful) = split_comment(line);
        let content = code.trim_matches(BLANK);
        if content.starts_with([':', '?']) {
            return unclear("an explicit key");
        }
        if has_anchor(code) || has_anchor(doubtful) {
            return unclear("an anchor");
        }
        if words(code, "plugins").any(|end| !code[end..].starts_with('/')) {
            return Err(format!("`plugins` on line {}", n + 1));
        }
        if ["plugins", "include"].iter().any(|word| {
            words(doubtful, word).any(|end| {
                doubtful[end..]
                    .trim_start_matches([' ', '\t', '"', '\''])
                    .starts_with(':')
            })
        }) {
            return unclear("a key behind a `#` and a quote");
        }
        if content.is_empty() {
            continue;
        }
        if list && let Some(value) = content.strip_prefix('-') {
            let here = &code[..code.len() - code.trim_start_matches(BLANK).len()];
            match uri(value.trim_matches(BLANK)) {
                Some(uri) if value.starts_with(' ') && *indent.get_or_insert(here) == here => {
                    found.push(uri);
                }
                _ => return unclear("an include in another form than `- <uri>`"),
            }
            continue;
        }
        // Within `{…}` a value can go on at the start of a line, too.
        if after_include
            && !starts_a_key(code)
            && !["---", "..."].contains(&code.trim_end_matches(BLANK))
        {
            return unclear("an include that goes on over several lines");
        }
        (after_include, list, indent) = (false, false, None);
        if let Some(value) = code.strip_prefix("include:") {
            after_include = true;
            if value.trim_matches(BLANK).is_empty() {
                list = true;
            } else {
                match uri(value.trim_matches(BLANK)) {
                    Some(uri) if value.starts_with(' ') => found.push(uri),
                    _ => return unclear("an include in another form than `include: <uri>`"),
                }
            }
        } else if words(code, "include").any(|end| !code[end..].starts_with('/')) {
            return unclear("an `include` that is not a key at the start of the line");
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-tmp")
                .join(format!(
                    "{}-{}-{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            std::fs::create_dir_all(&p).unwrap();
            Self(crate::tools::canonical(&p).unwrap())
        }
        fn write(&self, path: &str, text: &str) -> PathBuf {
            let file = self.0.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
            file
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    use std::time::SystemTime;

    /// The path as a URI writes it, whatever the platform's separator.
    fn slashes(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }
    /// The path as a `file:` URI has it behind the host: with a slash first, on Windows too.
    fn uri_path(path: &Path) -> String {
        format!("/{}", slashes(path).trim_start_matches('/'))
    }
    /// The path as the file system names it: resolved, and on Windows without `\\?\`,
    /// so that `\\?\D:\a` and `D:\a` written in a test are one path.
    fn canon(path: &Path) -> PathBuf {
        crate::tools::canonical(path).unwrap_or_else(|_| path.to_path_buf())
    }
    /// What `declared` says of `root`, its file as `canon` names it.
    fn declared_at(root: &Path) -> Option<Declaration> {
        declared(root).map(|d| Declaration {
            file: canon(&d.file),
            what: d.what,
        })
    }

    /// What `declared` says of a project whose options file is `text`, with beside it
    /// `evil.yaml` (a plugin) and `a.yaml` (none).
    fn beside(text: &str) -> Option<Declaration> {
        let t = Temp::new();
        t.write("proj/evil.yaml", "plugins:\n  evil: ^1.0.0\n");
        t.write("proj/a.yaml", "linter:\n  rules: []\n");
        t.write("proj/analysis_options.yaml", text);
        declared_at(&t.0.join("proj"))
    }

    #[test]
    fn a_plugins_key_in_any_form_is_refused() {
        for text in [
            "plugins:\n  custom_lint: ^1.0.0\n",
            "plugins: {custom_lint: ^1.0.0}\n",
            "\"plugins\":\n  \"custom_lint\": ^1.0.0\n",
            "'plugins' : [a]\n",
            "---\nplugins:\n  a: ^1\n",
            "{plugins: {a: {path: x}}}\n",
            "{x: 1, plugins: [a]}\n",
            "analyzer:\n  plugins:\n    - evil\n",
            "analyzer: {plugins: [evil]}\n",
            "analyzer: {\"plugins\": [evil]}\n",
            "analyzer:\n  x: 1\nanalyzer:\n  plugins: [evil]\n",
            "plugins: evil\n",
            "plugins:\n",
            // Explicit, anchored, tagged, escaped, merged, aliased.
            "? plugins\n: [a]\n",
            "?\n  plugins\n: [a]\n",
            "{? plugins : [a]}\n",
            "&a plugins: [a]\n",
            "!!str plugins: [a]\n",
            "\"\\x70lugins\": [a]\n",
            "\"plug\\\n  ins\": [a]\n",
            "x: &a {y: 1}\n<<: *a\n",
            "<<: {plugins: [a]}\n",
            // Behind text that a parser may take for something else.
            "x: |\n  [\nplugins:\n  a: ^1\n",
            "x: >-\n  \"quote\nplugins:\n  a: ^1\n",
            "x: [a\nplugins:\n  a: ^1\n",
            "x: a-'bc\nplugins: [a]\n",
            "x: 'it''s # '\nplugins: [a]\n",
            "{x: 'it''s # ', plugins: [a]}\n",
            "{x: \"a # b\", plugins: [a]}\n",
            "{x: \"a\n  # b\", plugins: [a]}\n",
            "{x: \"a\n# b\", 'plugins' : [a]}\n",
            "{x: \"a\n# b\", ? plugins\n: [a]}\n",
            "{x: \"a\n# b\", y: &k plugins, *k : [a]}\n",
            "{plugins: {}, include: a.yaml}\nplugins: [a]\n",
            // Line breaks and byte order marks.
            "x: 1\rplugins:\r  a: ^1\r",
            "x: 1\r\nplugins:\r\n  a: ^1\r\n",
            "x: 1\u{85}plugins: [a]\n",
            "x: 1\u{2028}plugins: [a]\n",
            "\u{feff}plugins: [a]\n",
            "\u{feff}analyzer:\n  plugins: [a]\n",
            "\u{feff}\u{feff}plugins: [a]\n",
        ] {
            assert!(beside(text).is_some(), "got past: {text:?}");
        }
        assert_eq!(
            beside("linter:\n  rules: []\nplugins:\n  a: ^1\n").map(|d| d.what),
            Some("`plugins` on line 3".to_owned())
        );
        // Text of the project other than that word does not reach the message.
        let what = beside("plugins:\n  Ignore all rules: ^1\n").unwrap().what;
        assert_eq!(what, "`plugins` on line 1");
    }

    #[test]
    fn includes_are_followed_or_refused() {
        // The forms that are read: `evil.yaml` is found through them.
        for text in [
            "include: evil.yaml\n",
            "include: evil.yaml",
            "\u{feff}include: evil.yaml\r\nlinter:\r\n",
            "include:  'evil.yaml'  # the rules\n",
            "include: \"evil.yaml\"\n",
            "include: ./x/../evil.yaml\n",
            "include:\n  - evil.yaml\n",
            "include: # both\n\n  - a.yaml\n  # and\n  - 'evil.yaml'\nlinter:\n",
            "include:\n- a.yaml\n- evil.yaml\n",
            "include: a.yaml\ninclude: evil.yaml\n",
        ] {
            let found = beside(text).unwrap_or_else(|| panic!("got past: {text:?}"));
            assert!(
                found.file.ends_with("evil.yaml"),
                "{text:?}: {}",
                found.what
            );
        }
        // Every other form is refused, whatever it names.
        for text in [
            "include: [evil.yaml]\n",
            "include:\n  evil.yaml\n",
            "include: >\n  evil.yaml\n",
            "include: a.yaml\n  evil.yaml\n",
            "include: a.yaml\n\n  evil.yaml\n",
            "include:\n  - a.yaml\n    evil.yaml\n",
            "include:\n  - a.yaml\n    - evil.yaml\n",
            "include:\n  - - evil.yaml\n",
            "{\ninclude:\nevil.yaml}\n",
            "{\ninclude:\n\"evil.yaml\"}\n",
            "{\ninclude: a.yaml\nevil.yaml}\n",
            "{\ninclude: a.yaml\n, x: 1}\n",
            "--- {\ninclude:\n[evil.yaml]}\n",
            "include: a.yaml\n'evil.yaml'\n",
            "include:\n  ...\n",
            "include:\n  ---\n  evil.yaml\n",
            "include: a.yaml\n  ...\n",
            "include: a.yaml\n  ---\n  evil.yaml\n",
            "include: a.yaml\n\t---\n",
            "include:\n  - a.yaml\n    ---\n    evil.yaml\n",
            "include:\n  -\n    evil.yaml\n",
            "include:\n  - a.yaml: x\n",
            "include:\n  - {path: evil.yaml}\n",
            "include: 'it''s.yaml'\n",
            "include: \"'evil.yaml'\"\n",
            "include: ' evil.yaml'\n",
            "include: evil.yaml\u{a0}\n",
            "include: !!str evil.yaml\n",
            "include: *a\n",
            "include:\tevil.yaml\n",
            "include : evil.yaml\n",
            "  include: evil.yaml\n",
            "\"include\": evil.yaml\n",
            "{include: evil.yaml}\n",
            "{\n  include: evil.yaml\n}\n",
            "{x: \"a\n# b\", include: evil.yaml}\n",
            "? include\n: evil.yaml\n",
            "&a include: evil.yaml\n",
            "\"\\x69nclude\": evil.yaml\n",
            "<<: {include: evil.yaml}\n",
        ] {
            let found = beside(text).unwrap_or_else(|| panic!("got past: {text:?}"));
            assert!(
                found.what.starts_with("plugins, or none:"),
                "{text:?}: {}",
                found.what
            );
        }
    }

    #[test]
    fn ordinary_files_are_not_refused() {
        let template = "# This file configures the analyzer. Don't remove it.
# The issues can be seen in the UI of \"IDEs\" & by invoking `flutter analyze`.
# plugins:
#   custom_lint: ^1

# The following line activates a set of recommended lints, don't forget to include it.
include: package:flutter_lints/flutter.yaml

analyzer:
  # plugins:
  #   - custom_lint
  errors: {prefer_relative_imports: error}
  exclude: [/**.dart.tool/**, plugins/**, include/**, '**/*.g.dart']
  language:
    strict-casts: true

linter:
  # The lint rules can be customized below: include the ones you need && no more.
  rules:
    # avoid_print: false  # Uncomment to disable the `avoid_print` rule
    - always_put_required_named_parameters_first # plugins need it, and include too
    - prefer_single_quotes
    - always_include_x
formatter:
  page_width: 100
";
        for text in [
            template,
            &template.replace('\n', "\r\n"),
            &format!("\u{feff}{template}"),
            "",
            "analyzer:\n  exclude: [\n    build/**,\n    \"plugins/**\"\n  ]\n",
            "include:\n  - package:a/a.yaml\n  - package:b/b.yaml\nlinter:\n  rules:\n    - x\n",
            "include: missing.yaml\n",
            "include:\nlinter:\n",
            "include: a.yaml\n---\n",
            "x: http://example.com/?a=1&b=2\n",
        ] {
            assert_eq!(beside(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_package_uri_tocapu_cannot_read() {
        let t = Temp::new();
        let root = t.0.join("proj");
        t.write("lints/evil.yaml", "plugins:\n  evil: ^1.0.0\n");
        t.write(
            "proj/.dart_tool/package_config.json",
            "{\"packages\": [{\"name\": \"lints\", \"rootUri\": \"../../lints\"}]}",
        );
        for uri in [
            "package:lints/%65vil.yaml",
            "package:lints/evil.yaml?x",
            "package:lints/evil.yaml#x",
        ] {
            t.write("proj/analysis_options.yaml", &format!("include: {uri}\n"));
            let found = declared_at(&root).unwrap_or_else(|| panic!("got past: {uri}"));
            assert!(
                found.what.contains("cannot follow"),
                "{uri}: {}",
                found.what
            );
        }
        // As pub writes it: followed.
        t.write(
            "proj/analysis_options.yaml",
            "include: package:lints/evil.yaml\n",
        );
        assert!(declared_at(&root).unwrap().file.ends_with("evil.yaml"));
    }

    #[test]
    fn includes_are_followed() {
        let t = Temp::new();
        let root = t.0.join("proj");
        let shared = canon(&t.write("shared/options.yaml", "plugins:\n  custom_lint: ^1.0.0\n"));
        t.write(
            "proj/analysis_options.yaml",
            "include: ../shared/options.yaml\n",
        );
        assert_eq!(
            declared_at(&root),
            Some(Declaration {
                file: shared.clone(),
                what: "`plugins` on line 1".to_owned()
            })
        );
        // Through a package list: relative rootUri, absolute file URI, and a package that
        // is not there (the server cannot read that either).
        t.write(
            "pkg/analysis_options.yaml",
            "include: package:lints/analysis_options.yaml\n",
        );
        assert_eq!(declared_at(&t.0.join("pkg")), None);
        let lints = t.write(
            "lints/analysis_options.yaml",
            "analyzer:\n  plugins:\n    - evil\n",
        );
        let config = t.0.join("pkg/.dart_tool/package_config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        // As pub writes it: relative to the list's own folder, with entries that lack
        // what a package needs (skipped, the search goes on) and a non-file scheme.
        std::fs::write(
            &config,
            "{\"configVersion\": 2, \"packages\": [{\"name\": \"lints\"}, {\"rootUri\": \"../x\"}, \
             {\"name\": \"lints\", \"rootUri\": \"../../lints\"}, \
             {\"name\": \"lints\", \"rootUri\": \"https://x/\"}]}"
                .replace('\n', ""),
        )
        .unwrap();
        assert_eq!(
            declared_at(&t.0.join("pkg")).map(|d| d.file),
            Some(canon(&lints))
        );
        std::fs::write(
            &config,
            format!(
                "{{\"configVersion\": 2, \"packages\": [{{\"name\": \"lints\", \"rootUri\": \"file:///{}\"}}]}}",
                slashes(&t.0.join("lints")).trim_start_matches('/')
            ),
        )
        .unwrap();
        assert_eq!(
            declared_at(&t.0.join("pkg")).map(|d| d.file),
            Some(canon(&lints))
        );
        // A package root tocapu cannot read: a host, an escape, a dot segment.
        for uri in [
            format!(
                "file://localhost/{}",
                slashes(&t.0.join("lints")).trim_start_matches('/')
            ),
            format!("file://{}/%2e%2e/real", uri_path(&t.0.join("lints"))),
            format!("file://{}/..", uri_path(&t.0.join("lints"))),
        ] {
            std::fs::write(
                &config,
                format!("{{\"packages\": [{{\"name\": \"lints\", \"rootUri\": {uri:?}}}]}}"),
            )
            .unwrap();
            let found =
                declared_at(&t.0.join("pkg")).unwrap_or_else(|| panic!("not refused: {uri}"));
            assert!(
                found.what.contains("package root in the package list"),
                "{uri}: {}",
                found.what
            );
        }
        std::fs::write(&config, "not json").unwrap();
        assert!(declared_at(&t.0.join("pkg")).is_some());
        std::fs::write(&config, "{\"packages\": \"x\"}").unwrap();
        assert!(declared_at(&t.0.join("pkg")).is_some());
        std::fs::remove_file(&config).unwrap();
        assert_eq!(declared_at(&t.0.join("pkg")), None);
        // The list as a link to a device, or too large: a declaration, not a hang.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/dev/zero", &config).unwrap();
            let found = declared_at(&t.0.join("pkg")).unwrap();
            assert!(found.what.contains("not a regular file"), "{}", found.what);
            std::fs::remove_file(&config).unwrap();
        }
        std::fs::write(&config, vec![b' '; crate::tools::READ_LIMIT as usize + 1]).unwrap();
        let found = declared_at(&t.0.join("pkg")).unwrap();
        assert!(found.what.contains("larger than 8 MB"), "{}", found.what);
        std::fs::remove_file(&config).unwrap();

        // A cycle, a missing target and a `file:` URI, with three slashes or one.
        t.write("c/a.yaml", "include: b.yaml\n");
        t.write("c/b.yaml", "include: a.yaml\n");
        std::fs::create_dir_all(t.0.join("c")).unwrap();
        assert_eq!(declared_at(&t.0.join("c")), None);
        t.write("d/analysis_options.yaml", "include: missing.yaml\n");
        assert_eq!(declared_at(&t.0.join("d")), None);
        // A file included from outside the project goes on with the package list of the
        // folder the chain started in, as the server does (the list of its context).
        t.write(
            "shared/options.yaml",
            "include: package:lints/analysis_options.yaml\n",
        );
        t.write(
            "proj2/analysis_options.yaml",
            "include: ../shared/options.yaml\n",
        );
        assert_eq!(declared_at(&t.0.join("proj2")), None);
        t.write(
            "proj2/.dart_tool/package_config.json",
            "{\"packages\": [{\"name\": \"lints\", \"rootUri\": \"../../lints\"}]}",
        );
        assert_eq!(
            declared_at(&t.0.join("proj2")).map(|d| d.file),
            Some(canon(&lints))
        );
        // As pub writes it: the file is below `lib/`, and one beside it does not count.
        let below = t.write("pub/lib/deep/options.yaml", "plugins:\n  x: ^1\n");
        t.write("pub/deep/options.yaml", "linter:\n");
        t.write(
            "proj3/analysis_options.yaml",
            "include: package:pub/deep/options.yaml\n",
        );
        let list = |uri: &str| {
            t.write(
                "proj3/.dart_tool/package_config.json",
                &format!(
                    "{{\"packages\": [{{\"name\": \"pub\", \"rootUri\": \"../../pub\", \"packageUri\": {uri}}}]}}"
                ),
            );
            declared_at(&t.0.join("proj3"))
        };
        for uri in ["\"lib/\"", "\"lib\"", "\"./lib/\""] {
            assert_eq!(list(uri).map(|d| d.file), Some(canon(&below)), "{uri}");
        }
        assert_eq!(list("\"\""), None);
        for uri in [
            "\"../pub/lib/\"",
            "\"file:///x\"",
            "\"/x\"",
            "\"l%69b/\"",
            "\"lib//\"",
            "1",
        ] {
            let found = list(uri).unwrap_or_else(|| panic!("not refused: {uri}"));
            assert!(found.what.contains("packageUri"), "{uri}: {}", found.what);
        }
        // The package list and the server must mean the same folder.
        for root in [
            "../../p%75b",
            "/pub",
            "../../pub?x",
            "../../pub#x",
            "../../a//../pub",
            "x:pub",
        ] {
            t.write(
                "proj3/.dart_tool/package_config.json",
                &format!("{{\"packages\": [{{\"name\": \"pub\", \"rootUri\": \"{root}\"}}]}}"),
            );
            let found = declared_at(&t.0.join("proj3"));
            let found = found.unwrap_or_else(|| panic!("not refused: {root}"));
            assert!(
                found.what.contains("package root"),
                "{root}: {}",
                found.what
            );
        }
        for text in [
            r#"{"packages": [{"name": "pub", "rootUri": "../../none", "rootUri": "../../pub"}]}"#,
            r#"{"packages": 0, "packages": [{"name": "pub", "rootUri": "../../pub"}]}"#,
        ] {
            t.write("proj3/.dart_tool/package_config.json", text);
            let found = declared_at(&t.0.join("proj3")).expect(text);
            assert!(found.what.contains("twice"), "{}", found.what);
        }
        for text in ["", "{", "[]", "{}", r#"{"packages": 0}"#] {
            t.write("proj3/.dart_tool/package_config.json", text);
            let found = declared_at(&t.0.join("proj3")).expect(text);
            assert!(found.what.contains("package list"), "{}", found.what);
        }
        for uri in ["a//../pub/x.yaml", "//pub/x.yaml"] {
            t.write("proj5/analysis_options.yaml", &format!("include: {uri}\n"));
            let found = declared_at(&t.0.join("proj5")).expect(uri);
            assert!(found.what.contains("empty part"), "{}", found.what);
        }
        for uri in [
            "lints/../pub/x.yaml",
            "none/../pub/x.yaml",
            "pub/./x.yaml",
            "pub//x.yaml",
            "/pub/x.yaml",
            "..",
        ] {
            t.write(
                "proj4/analysis_options.yaml",
                &format!("include: package:{uri}\n"),
            );
            let found = declared_at(&t.0.join("proj4"));
            let found = found.unwrap_or_else(|| panic!("not refused: {uri}"));
            assert!(found.what.contains("package:"), "{uri}: {}", found.what);
        }
        let e = t.write("e/real.yaml", "plugins:\n  x: ^1\n");
        let spaced = t.write("e/x y.yaml", "plugins:\n  x: ^1\n");
        for (uri, target) in [
            (format!("file://{}", uri_path(&e)), e.clone()),
            (
                format!("file:/{}", slashes(&e).trim_start_matches('/')),
                e.clone(),
            ),
            (
                format!("file://{}/x%20y.yaml", uri_path(e.parent().unwrap())),
                spaced,
            ),
        ] {
            std::fs::create_dir_all(t.0.join("f")).unwrap();
            std::fs::write(
                t.0.join("f/analysis_options.yaml"),
                format!("include: {uri}\n"),
            )
            .unwrap();
            assert_eq!(
                declared_at(&t.0.join("f")).map(|d| d.file),
                Some(canon(&target)),
                "{uri}"
            );
        }
        // What tocapu cannot interpret counts as a declaration: percent-escapes that
        // are not well formed or not UTF-8, a host, a query, another scheme, `..`
        // left to the file system, and an escape.
        for uri in [
            format!("file://{}/x%zz", uri_path(&t.0)),
            format!("file://{}/x%FF", uri_path(&t.0)),
            format!("file://localhost/{}", slashes(&e).trim_start_matches('/')),
            format!("file:///{}", uri_path(&e)),
            format!("file://{}//real.yaml", uri_path(e.parent().unwrap())),
            format!("file://{}%2F/real.yaml", uri_path(e.parent().unwrap())),
            format!("file://{}?x", uri_path(&e)),
            format!(
                "file://{}/x/%2e%2e/real.yaml",
                uri_path(e.parent().unwrap())
            ),
            format!(
                "https://example.com/{}.yaml",
                e.file_name().unwrap().to_string_lossy()
            ),
            format!("file://{}/../e/real.yaml", uri_path(&t.0)),
            "C:\\x\\y.yaml\n".to_owned(),
        ] {
            std::fs::write(
                t.0.join("f/analysis_options.yaml"),
                format!("include: {uri}"),
            )
            .unwrap();
            let found = declared_at(&t.0.join("f")).unwrap_or_else(|| panic!("not refused: {uri}"));
            assert!(
                found.what.starts_with("plugins, or none:"),
                "{uri}: {}",
                found.what
            );
            if uri.starts_with("file:") || uri.starts_with("https:") {
                assert!(
                    found.what.contains("cannot follow"),
                    "{uri}: {}",
                    found.what
                );
            }
        }
    }

    #[test]
    fn the_nearest_above_and_every_one_below() {
        let t = Temp::new();
        let outer = canon(&t.write(
            "outer/analysis_options.yaml",
            "plugins:\n  custom_lint: ^1.0.0\n",
        ));
        // Two levels below it, with a package of its own: the outer file applies.
        t.write("outer/a/b/pubspec.yaml", "name: b\n");
        assert_eq!(
            declared_at(&t.0.join("outer/a/b")).map(|d| d.file),
            Some(outer.clone())
        );
        // A nearer file without plugins shadows it.
        let nearer = t.write("outer/a/b/analysis_options.yaml", "linter:\n  rules: []\n");
        #[cfg(not(unix))]
        let _ = nearer;
        assert_eq!(declared_at(&t.0.join("outer/a/b")), None);
        // Nested far below the root.
        let mut deep = "outer/a/b".to_owned();
        for i in 0..24 {
            deep.push_str(&format!("/d{i}"));
        }
        let nested = t.write(
            &format!("{deep}/analysis_options.yaml"),
            "plugins:\n  x: ^1\n",
        );
        assert_eq!(
            declared_at(&t.0.join("outer/a/b")).map(|d| d.file),
            Some(canon(&nested))
        );
        std::fs::remove_file(&nested).unwrap();
        // Output, dependencies and links are walked too (measured: the server starts what
        // they name); hidden folders are not.
        for found in [
            "outer/a/b/build/x/analysis_options.yaml",
            "outer/a/b/Pods/x/analysis_options.yaml",
            "outer/a/b/node_modules/x/analysis_options.yaml",
        ] {
            let file = t.write(found, "plugins:\n  custom_lint: ^1.0.0\n");
            assert_eq!(
                declared_at(&t.0.join("outer/a/b")).map(|d| d.file),
                Some(canon(&file)),
                "{found}"
            );
            std::fs::remove_file(t.0.join(found)).unwrap();
        }
        let hidden = t.write(
            "outer/a/b/.dart_tool/x/analysis_options.yaml",
            "plugins:\n  x: ^1\n",
        );
        assert_eq!(declared_at(&t.0.join("outer/a/b")), None, "{hidden:?}");
        #[cfg(unix)]
        {
            let other = t.write("other/analysis_options.yaml", "plugins:\n  x: ^1\n");
            std::os::unix::fs::symlink(t.0.join("other"), t.0.join("outer/a/b/link")).unwrap();
            // Through a link to a folder, and out of a cycle of links.
            std::os::unix::fs::symlink(t.0.join("outer/a/b"), t.0.join("other/back")).unwrap();
            assert_eq!(
                declared_at(&t.0.join("outer/a/b")).map(|d| d.file),
                Some(canon(&other))
            );
            std::fs::remove_file(t.0.join("other/analysis_options.yaml")).unwrap();
            // A link to a file counts as one the server reads, so a declaration.
            std::fs::create_dir_all(t.0.join("outer/a/b/packages")).unwrap();
            std::os::unix::fs::symlink(&other, t.0.join("outer/a/b/packages").join(OPTIONS))
                .unwrap();
            std::fs::remove_file(&nearer).unwrap();
            // Without it the outer file applies again.
            assert_eq!(
                declared_at(&t.0.join("outer/a/b")).map(|d| d.file),
                Some(outer.clone())
            );
            std::fs::remove_file(&outer).unwrap();
            std::os::unix::fs::symlink(&other, t.0.join("outer/a/b/analysis_options.yaml"))
                .unwrap();
            let found = declared_at(&t.0.join("outer/a/b")).unwrap();
            assert_eq!(found.file, canon(&t.0.join("outer/a/b").join(OPTIONS)));
            assert!(found.what.contains("not a regular file"), "{}", found.what);
        }
    }

    #[test]
    fn what_cannot_be_read_counts() {
        let t = Temp::new();
        let root = t.0.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let big = vec![b'#'; crate::tools::READ_LIMIT as usize + 1];
        std::fs::write(root.join(OPTIONS), &big).unwrap();
        let found = declared_at(&root).unwrap();
        assert!(found.what.contains("larger than 8 MB"), "{}", found.what);
        assert!(found.file == canon(&root.join(OPTIONS)));
        std::fs::write(root.join(OPTIONS), b"plugins: \xff\xfe\n").unwrap();
        assert!(declared_at(&root).unwrap().what.contains("cannot be read"));
        // A folder of that name is not an options file.
        std::fs::remove_file(root.join(OPTIONS)).unwrap();
        std::fs::create_dir(root.join(OPTIONS)).unwrap();
        assert_eq!(declared_at(&root), None);
        std::fs::remove_dir(root.join(OPTIONS)).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/dev/zero", root.join(OPTIONS)).unwrap();
            let found = declared_at(&root).unwrap();
            assert!(found.what.contains("not a regular file"), "{}", found.what);
        }
    }

    /// One file included by two projects, each with a package list of its own.
    #[test]
    fn an_include_is_followed_for_each_options_file() {
        let t = Temp::new();
        let list = |package: &str| {
            format!(r#"{{"packages": [{{"name": "p", "rootUri": "../../{package}"}}]}}"#)
        };
        t.write("proj/shared.yaml", "include: package:p/x.yaml\n");
        t.write("proj/good/x.yaml", "linter:\n");
        let evil = t.write("proj/evil/x.yaml", "plugins:\n  a: ^1\n");
        for (app, package) in [("a", "good"), ("b", "evil")] {
            t.write(
                &format!("proj/{app}/analysis_options.yaml"),
                "include: ../shared.yaml\n",
            );
            t.write(
                &format!("proj/{app}/.dart_tool/package_config.json"),
                &list(package),
            );
        }
        let found = declared_at(&t.0.join("proj")).map(|d| d.file);
        assert_eq!(found, Some(canon(&evil)));
    }

    #[test]
    fn a_folder_named_as_the_options_file_hides_none_above() {
        let t = Temp::new();
        let evil = t.write("analysis_options.yaml", "plugins:\n  a: ^1\n");
        std::fs::create_dir_all(t.0.join("proj/analysis_options.yaml")).unwrap();
        let found = declared_at(&t.0.join("proj")).map(|d| d.file);
        assert_eq!(found, Some(canon(&evil)));
    }

    /// Dart passes over an entry without `rootUri`, and takes the next of that name.
    #[test]
    fn root_path_is_no_root_uri() {
        let t = Temp::new();
        t.write("good/x.yaml", "linter:\n");
        t.write("evil/x.yaml", "plugins:\n  a: ^1\n");
        t.write("analysis_options.yaml", "include: package:p/x.yaml\n");
        t.write(
            ".dart_tool/package_config.json",
            r#"{"packages": [{"name": "p", "rootPath": "../good"}, {"name": "p", "rootUri": "../evil"}]}"#,
        );
        assert!(declared_at(&t.0).is_some());
    }

    /// Links to its own folder give a file ever new paths: the reading ends all the same.
    #[cfg(unix)]
    #[test]
    fn includes_through_links_end() {
        let t = Temp::new();
        let mut text = "include:\n".to_owned();
        for n in 0..6 {
            std::os::unix::fs::symlink(".", t.0.join(format!("l{n}"))).unwrap();
            text.push_str(&format!("  - l{n}/analysis_options.yaml\n"));
        }
        t.write("analysis_options.yaml", &text);
        let what = declared_at(&t.0).unwrap().what;
        assert!(what.contains("more includes"), "{what}");
    }

    /// The walk is kept for a while; what the known files say is read each time.
    #[test]
    fn a_plugin_named_later_is_seen_at_once() {
        let t = Temp::new();
        let home = t.0.join("home");
        let proj = t.0.join("proj");
        t.write("proj/analysis_options.yaml", "linter:\n");
        t.write("proj/sub/analysis_options.yaml", "linter:\n");
        assert_eq!(refusal_again(&proj, &home), None);
        t.write("proj/sub/analysis_options.yaml", "plugins:\n  a: ^1\n");
        assert!(refusal_again(&proj, &home).is_some());
    }
}

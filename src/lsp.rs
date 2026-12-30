use crate::{
    json::{self, Value},
    lang,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hasher;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

pub fn s(v: &str) -> Value {
    Value::Str(v.into())
}
pub fn obj(v: Vec<(&str, Value)>) -> Value {
    Value::Obj(v.into_iter().map(|(k, v)| (k.into(), v)).collect())
}
fn array(v: Vec<Value>) -> Value {
    Value::Arr(v)
}
fn number(v: u64) -> Value {
    Value::Num(v as f64)
}
fn encloses(outer: crate::edit::Range, inner: crate::edit::Range) -> bool {
    let key = |p: crate::edit::Position| (p.line, p.character);
    key(outer.start) <= key(inner.start) && key(outer.end) >= key(inner.end)
}
/// Flat `SymbolInformation`s (a `location` each) as the `DocumentSymbol` tree the others give:
/// nested by containment, the name marked as the selection range.
fn nest_flat(items: &[Value], text: &str, encoding: &str) -> Option<Vec<Value>> {
    struct Node {
        range: crate::edit::Range,
        name: String,
        kind: Value,
        location: Value,
        selection: Value,
        children: Vec<usize>,
    }
    fn build(nodes: &[Node], index: usize) -> Value {
        let node = &nodes[index];
        obj(vec![
            ("name", s(&node.name)),
            ("kind", node.kind.clone()),
            ("range", node.location.clone()),
            ("selectionRange", node.selection.clone()),
            (
                "children",
                array(
                    node.children
                        .iter()
                        .map(|child| build(nodes, *child))
                        .collect(),
                ),
            ),
        ])
    }
    let mut nodes: Vec<Node> = Vec::new();
    for item in items {
        let location = item.get("location").and_then(|l| l.get("range"))?;
        let range = crate::tools::lsp_range(location)?;
        let name = item.str_at("name").unwrap_or("").to_owned();
        // The name sits at the start of the range (`function name() {`, `export NAME=`).
        let selection = crate::edit::range_bytes(text, range, encoding)
            .ok()
            .and_then(|(start, end)| {
                let found = find_word(text.get(start..end)?, &name)?;
                Some(obj(vec![
                    ("start", position_at(text, start + found, encoding)),
                    (
                        "end",
                        position_at(text, start + found + name.len(), encoding),
                    ),
                ]))
            })
            .unwrap_or_else(|| location.clone());
        nodes.push(Node {
            range,
            name,
            kind: item.get("kind").cloned().unwrap_or(Value::Null),
            location: location.clone(),
            selection,
            children: Vec::new(),
        });
    }
    // Document order; the innermost range still open above is the parent.
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|i| {
        let r = nodes[*i].range;
        (
            r.start.line,
            r.start.character,
            std::cmp::Reverse((r.end.line, r.end.character)),
        )
    });
    let mut roots = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    for index in order {
        let range = nodes[index].range;
        while let Some(top) = open.last().copied() {
            if encloses(nodes[top].range, range) {
                break;
            }
            open.pop();
        }
        match open.last().copied() {
            Some(parent) => nodes[parent].children.push(index),
            None => roots.push(index),
        }
        open.push(index);
    }
    Some(roots.iter().map(|root| build(&nodes, *root)).collect())
}
/// Where `name` stands as a whole word in `text` (`function f() {` holds `f`, not the
/// `f` of `function`).
fn find_word(text: &str, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).find_map(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + name.len()..].chars().next();
        (before.is_none_or(|c| !word(c)) && after.is_none_or(|c| !word(c))).then_some(index)
    })
}
/// The position of the byte at `byte`, counted the way `encoding` counts.
fn position_at(text: &str, byte: usize, encoding: &str) -> Value {
    let before = text.get(..byte).unwrap_or(text);
    let line = before.matches('\n').count() as u64;
    let start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let content = &before[start..];
    let character = if encoding == "utf-8" {
        content.len() as u64
    } else {
        content.encode_utf16().count() as u64
    };
    obj(vec![
        ("line", number(line)),
        ("character", number(character)),
    ])
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut out = if path.starts_with('/') {
        "file://".to_string()
    } else {
        "file:///".to_string()
    };
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/ :".contains(&b) && b != b' ' {
            out.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[derive(Debug, Clone)]
pub enum Error {
    Timeout,
    Stopped,
    Rpc(i64, String),
    Loading(String),
    Other(String),
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "language server timed out"),
            Self::Stopped => write!(
                f,
                "the language server stopped; it is being restarted; call again"
            ),
            Self::Rpc(c, m) => write!(f, "language server error {c}: {m}"),
            Self::Loading(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

#[derive(Default)]
pub struct State {
    pub quiescent: bool,
    pub health: String,
    pub message: String,
    pub progress: String,
    pub progress_tokens: BTreeSet<String>,
    pub index_ended: Option<Instant>,
    /// When the current index or analysis run began; a run that began before a text was
    /// sent did not see it.
    pub index_began: Option<Instant>,
    /// What the server registered last (`registered_folders`), and their files at that time.
    folders: Vec<PathBuf>,
    folder_files: Stamps,
    /// Set when the server was told files changed; cleared when an index run ends.
    pub index_expected: Option<Instant>,
    /// When Intelephense last logged that it searches a folder for files to index: a run
    /// follows at once if that finds one, and nothing at all if it finds none.
    pub index_searched_at: Option<Instant>,
    /// The server said it is indexing or analysing (Intelephense's `indexingStarted` until
    /// its `indexingEnded`, Dart's `$/analyzerStatus` with `isAnalyzing`); nothing that
    /// waits for an index may run meanwhile.
    pub indexing: bool,
    pub requests: BTreeSet<String>,
    pub diagnostics: HashMap<PathBuf, Vec<Value>>,
    pub diagnostic_pushes: HashMap<PathBuf, u64>,
    /// When the last push for a file arrived (Intelephense's first one after an open is a reset).
    pub diagnostic_push_at: HashMap<PathBuf, Instant>,
    /// Document version the last push named (gopls names it).
    pub diagnostic_versions: HashMap<PathBuf, u64>,
    /// Intelephense: how many texts tocapu sent, file changes it announced and symbol
    /// re-reads it got so far. The server diagnoses a document with the symbols it holds of
    /// every other (it re-reads those only at an open, an outline request or a diagnosis of
    /// their own), so a push made before a later change may have resolved a name that no
    /// longer exists.
    pub definitions: u64,
    /// Intelephense: `definitions` as it stood when the last push for a file arrived.
    pub diagnosed_with: HashMap<PathBuf, u64>,
    /// Intelephense: when the server last read a file's symbols (`Client::take_symbols`).
    pub symbols_at: HashMap<PathBuf, Instant>,
    /// Files clangd is still building; its first push after a header change is stale.
    pub busy_files: std::collections::HashSet<PathBuf>,
    pub flycheck: Flycheck,
    flycheck_tokens: BTreeSet<String>,
    /// kotlin-lsp's `intellij/workspaceImportState`: `None` until one arrives; then
    /// `Some(None)` once every folder imported, `Some(Some(why))` when one did not.
    pub kotlin_import: Option<Option<String>>,
    pub kotlin_importing: bool,
    /// bash-language-server follows `source` only with a constant path; the files it said
    /// it could not follow are listed here, since their sourced files are not searched.
    pub source_gaps: BTreeSet<PathBuf>,
    /// bash-language-server linted nothing: it found no shellcheck executable (5.6).
    pub shellcheck_missing: bool,
}
impl State {
    /// An index or analysis run began: nothing that waits for one may run until it ends.
    fn index_run_started(&mut self) {
        self.indexing = true;
        self.index_ended = None;
        self.index_began = Some(Instant::now());
        self.progress = "indexing".into();
    }
    fn index_run_ended(&mut self) {
        self.indexing = false;
        self.index_ended = Some(Instant::now());
        self.index_expected = None;
        self.progress = "index ended".into();
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Flycheck {
    #[default]
    NotRun,
    Running,
    Finished,
}

fn flycheck_transition(state: Flycheck, params: &Value, tokens: &mut BTreeSet<String>) -> Flycheck {
    let Some(token) = params.str_at("token") else {
        return state;
    };
    let Some(value) = params.get("value") else {
        return state;
    };
    let title = value.str_at("title").unwrap_or("");
    let relevant = token.contains("flycheck")
        || title.starts_with("cargo check")
        || title.starts_with("cargo clippy")
        || tokens.contains(token);
    if !relevant {
        return state;
    }
    match value.str_at("kind") {
        Some("begin") => {
            tokens.insert(token.to_owned());
            Flycheck::Running
        }
        Some("end") => {
            tokens.remove(token);
            if tokens.is_empty() {
                Flycheck::Finished
            } else {
                Flycheck::Running
            }
        }
        _ => state,
    }
}
/// `None` while kotlin-lsp is still importing; once its phase is `FINISHED`, the
/// folders that did not import (`BLOCKED: noBuildSystemFound`, `FAILED: Gradle sync
/// failed`), or `Some(None)` when all did. Shapes probed from kotlin-lsp 271.3588.
fn kotlin_import_state(params: &Value) -> Option<Option<String>> {
    if params.str_at("phase") != Some("FINISHED") {
        return None;
    }
    let problems: Vec<String> = params
        .get("folders")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|f| f.str_at("status") != Some("SUCCESS"))
        .map(|f| {
            let status = f.str_at("status").unwrap_or("UNKNOWN");
            match f.str_at("message").filter(|m| !m.is_empty()) {
                Some(message) => format!("{status}: {message}"),
                None => status.to_owned(),
            }
        })
        .collect();
    Some((!problems.is_empty()).then(|| problems.join("; ")))
}

/// Some kotlin-lsp builds never send `intellij/workspaceImportState`; a failed Gradle
/// import shows only as an error `window/showMessage` ("Found 1 JDK's, but none of them
/// is compatible with Gradle…", probed from "Kotlin LSP by JetBrains" 0.1).
fn kotlin_import_error(params: &Value) -> Option<String> {
    if params.get("type") != Some(&Value::Num(1.0)) {
        return None;
    }
    let message = params.str_at("message")?;
    let lower = message.to_lowercase();
    ["gradle", "maven", "jdk", "import"]
        .iter()
        .any(|w| lower.contains(w))
        .then(|| {
            format!(
                "FAILED: {}",
                message.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        })
}

fn loading_message(language: lang::Lang, state: &State, elapsed: Duration) -> String {
    let detail = if !state.message.is_empty() {
        &state.message
    } else if !state.progress.is_empty() {
        &state.progress
    } else {
        "no status yet"
    };
    format!(
        "{} is still loading ({detail}, {} s so far); call again",
        language.display(),
        elapsed.as_secs()
    )
}

pub fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?;
    if !encoded.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::new();
    let mut it = encoded.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hi = (it.next()? as char).to_digit(16)?;
            let lo = (it.next()? as char).to_digit(16)?;
            bytes.push((hi * 16 + lo) as u8);
        } else {
            bytes.push(b);
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    #[cfg(windows)]
    {
        let b = path.as_bytes();
        if b.first() == Some(&b'/')
            && b.get(1).is_some_and(u8::is_ascii_alphabetic)
            && b.get(2) == Some(&b':')
        {
            let mut p = path.get(1..)?.replace('/', "\\");
            p.replace_range(..1, &p.get(..1)?.to_ascii_uppercase());
            return Some(PathBuf::from(p));
        }
    }
    Some(PathBuf::from(path))
}
type Pending = HashMap<u64, mpsc::Sender<Value>>;
type Relay = Arc<dyn Fn(&str, &Value) -> Option<Value> + Send + Sync>;
pub struct Client {
    language: lang::Lang,
    /// What a Swift project must not have (DESIGN §6.4).
    swift: Option<crate::confine::Swift>,
    child: Mutex<Child>,
    #[cfg(windows)]
    job: Mutex<Option<Job>>,
    out: Outbox,
    pending: Arc<Mutex<Pending>>,
    pub state: Arc<Mutex<State>>,
    dead: Arc<AtomicBool>,
    next: AtomicU64,
    /// Open documents: version, text last sent, use order, when that text was sent.
    docs: Mutex<HashMap<PathBuf, (u64, String, u64, Instant)>>,
    doc_clock: AtomicU64,
    pub encoding: Mutex<String>,
    pub spawned: Instant,
    pub initialized: Mutex<Duration>,
    index_required: bool,
    /// The server advertised `renameProvider`; the free Intelephense does not, and its
    /// rename answers nothing instead of refusing.
    pub rename_provider: AtomicBool,
    /// The server advertised `implementationProvider`; Intelephense 1.14 does not.
    pub implementation_provider: AtomicBool,
    /// The server takes `textDocument/didSave`; the Dart server does not (3.14).
    save_support: AtomicBool,
    /// The project root and what its files looked like at the last call (see `watches`).
    watched: Mutex<(PathBuf, Stamps)>,
    /// Swift without a project file sourcekit-lsp reads: the index tocapu built for it
    /// (src/swift.rs), which the server was started on instead of the project.
    index: Option<Arc<crate::swift::Index>>,
    /// Bash: a file another program deleted; bash-language-server forgets no file it
    /// parsed, so the server has to start again before the next cross-file request.
    pub restart_pending: AtomicBool,
    /// The files that rust-analyzer was told of and may not have read yet, each with its text then
    /// (cargo can write `Cargo.lock` again at any time), and when the last of them was told or read.
    unread: Mutex<(Instant, HashMap<PathBuf, ServerText>)>,
    relay: Arc<Mutex<Option<Relay>>>,
}

/// A hash of the text as rust-analyzer has it. `None`: there is no such file.
type ServerText = Option<u64>;
fn server_text(path: &Path) -> ServerText {
    // A file that became a link to a device counts as gone (`stamps`), and has no end.
    if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    // It takes a file that is not UTF-8 as empty.
    let text = String::from_utf8(std::fs::read(path).ok()?).unwrap_or_default();
    Some(text_hash(&text))
}
/// Without the byte order mark and the carriage returns, of which the server takes out some.
fn text_hash(text: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    for part in text.trim_start_matches('\u{feff}').split('\r') {
        hasher.write(part.as_bytes());
    }
    hasher.finish()
}

/// Modification time and length of each watched file.
type Stamps = HashMap<PathBuf, (std::time::SystemTime, u64)>;
/// How long an index run must have been over before a cross-file request is sent: the
/// servers other than Intelephense may start their next run within a second. Intelephense
/// emits `indexingEnded` once its queue is empty and re-indexes only when told of a change
/// (measured on 1.14.4: references asked at once were complete).
fn index_quiet(language: lang::Lang) -> Duration {
    if language == lang::Lang::Php {
        Duration::ZERO
    } else {
        Duration::from_secs(1)
    }
}
/// Intelephense at start without an index run so far: its log line says it searched a
/// folder for files to index, and a run begins the moment that finds one. When the stored
/// state covers every file nothing follows; half a second after the last line the search
/// is over (measured: 29 ms for 1,100 files, so some 20,000 fit). Until then, and without
/// the line at all, the fixed wait after start applies.
fn index_searched(language: lang::Lang, state: &State) -> bool {
    language == lang::Lang::Php
        && state.index_began.is_none()
        && state
            .index_searched_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(500))
}

/// The servers told of files another program created, changed or deleted since the last call
/// (`Client::outside_changes`): gopls, basedpyright and rust-analyzer (as it is set here) keep
/// the old text of a closed file until the client says it changed (basedpyright sees a change
/// but not a new file); sourcekit-lsp, Intelephense and bash-language-server see no such file at
/// all; the others watch the files themselves.
fn watches(language: lang::Lang) -> bool {
    matches!(
        language,
        lang::Lang::Swift
            | lang::Lang::Go
            | lang::Lang::Python
            | lang::Lang::Rust
            | lang::Lang::Php
            | lang::Lang::Bash
    )
}
fn watched_file(language: lang::Lang, name: &str) -> bool {
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    match language {
        lang::Lang::Swift => ext == "swift",
        lang::Lang::Rust => {
            ext == "rs" || matches!(name, "Cargo.toml" | "Cargo.lock" | "rust-analyzer.toml")
        }
        lang::Lang::Go => ext == "go" || matches!(name, "go.mod" | "go.sum" | "go.work"),
        lang::Lang::Python => {
            matches!(ext, "py" | "pyi") || matches!(name, "pyproject.toml" | "pyrightconfig.json")
        }
        lang::Lang::Php => ext == "php",
        lang::Lang::Bash => lang::Lang::from_path(Path::new(name)) == Some(lang::Lang::Bash),
        _ => false,
    }
}
// ponytail: walks the project on each call; keep a watcher thread if a project is large enough to notice.
/// Only regular files, but for Rust: a link (to a folder with thousands of files, to a device that
/// never ends, to a file outside the project) is neither recorded nor read (`outside_changes`).
fn stamps<'a>(roots: impl IntoIterator<Item = &'a PathBuf>, language: lang::Lang) -> Stamps {
    /// `linked`: a symbolic link led here. Links from there are not followed, or folders that link to
    /// each other would be walked without end.
    fn walk(
        dir: &Path,
        language: lang::Lang,
        root: bool,
        linked: bool,
        seen: &mut HashSet<PathBuf>,
        out: &mut Stamps,
    ) {
        // One root can be inside another.
        if !seen.insert(dir.to_path_buf()) {
            return;
        }
        let entries: Vec<_> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        let rust = language == lang::Lang::Rust;
        let holds = |name| rust && entries.iter().any(|e| e.file_name() == name);
        // Cargo marks its target folder, under any name, but not one that was there before.
        if !root && (holds("CACHEDIR.TAG") || holds("pyvenv.cfg")) {
            // It can be a root too, which comes later.
            seen.remove(dir);
            return;
        }
        let package = holds("Cargo.toml");
        for entry in &entries {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let skipped = name.starts_with('.')
                    || matches!(&*name, "node_modules" | "__pycache__")
                    // In Rust it can be a module.
                    || name == "venv" && !rust
                    || language == lang::Lang::Go && name == "vendor"
                    || package && name == "target";
                if !skipped {
                    walk(&entry.path(), language, false, linked, seen, out);
                }
            } else if kind.is_symlink() && rust && !watched_file(language, &name) {
                // rust-analyzer follows them too. Not beside a manifest: Bazel and Nix put links to
                // their whole output there. The folders that cargo knows by name are the project's.
                let path = entry.path();
                let real = |path: &Path| std::fs::canonicalize(path).ok();
                if !linked
                    && (!package || matches!(&*name, "src" | "tests" | "benches" | "examples"))
                    && !name.starts_with('.')
                    && path.is_dir()
                    && let (Some(here), Some(target)) = (real(dir), real(&path))
                    && !here.starts_with(&target)
                {
                    walk(&path, language, false, true, seen, out);
                }
            } else if watched_file(language, &name)
                && let Ok(meta) = if rust {
                    std::fs::metadata(entry.path())
                } else {
                    entry.metadata()
                }
                // Not a pipe or a device, which has no end.
                && meta.is_file()
                && let Ok(time) = meta.modified()
            {
                out.insert(entry.path(), (time, meta.len()));
            }
        }
    }
    let (mut seen, mut out) = (HashSet::new(), HashMap::new());
    for root in roots {
        walk(root, language, true, false, &mut seen, &mut out);
    }
    out
}
/// The folders whose Rust files the server asks to be told about: also path dependencies outside the
/// project and the output of build scripts.
fn registered_folders(params: &Value) -> Vec<PathBuf> {
    let list = |value: Option<&Value>| value.and_then(Value::as_array).unwrap_or(&[]).to_vec();
    list(params.get("registrations"))
        .iter()
        .filter_map(|registration| registration.get("registerOptions"))
        .flat_map(|options| list(options.get("watchers")))
        .filter_map(|watcher| {
            let folder = watcher.str_at("globPattern")?.strip_suffix("/**/*.rs")?;
            Some(PathBuf::from(folder))
        })
        .collect()
}
/// The files that differ: 1 is created, 2 changed, 3 deleted (the types of
/// `workspace/didChangeWatchedFiles`).
fn changed_paths(before: &Stamps, now: &Stamps) -> Vec<(PathBuf, u64)> {
    now.iter()
        .filter_map(|(path, stamp)| match before.get(path) {
            Some(old) if old == stamp => None,
            None => Some((path, 1)),
            Some(_) => Some((path, 2)),
        })
        .chain(
            before
                .keys()
                .filter(|path| !now.contains_key(*path))
                .map(|path| (path, 3)),
        )
        .map(|(path, kind)| (path.clone(), kind))
        .collect()
}
/// The `changes` of `workspace/didChangeWatchedFiles`.
fn changed_files(changes: &[(PathBuf, u64)]) -> Vec<Value> {
    changes
        .iter()
        .map(|(path, kind)| obj(vec![("uri", s(&uri(path))), ("type", number(*kind))]))
        .collect()
}
/// Whether there can be a package that was not there before: a new file (its folder may have held only
/// files for another system), or one that was still empty.
fn new_go_package(before: &Stamps, now: &Stamps) -> bool {
    now.iter()
        .any(|(path, (_, len))| *len > 0 && before.get(path).is_none_or(|(_, len)| *len == 0))
}

fn relay_triples(params: &Value) -> Vec<(Value, String, Value)> {
    params
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter_map(|v| {
            let a = v.as_array()?;
            if a.len() != 3 {
                return None;
            }
            Some((a[0].clone(), a[1].as_str()?.to_owned(), a[2].clone()))
        })
        .collect()
}
fn relay_response(id: Value, body: Value) -> Value {
    array(vec![array(vec![id, body])])
}
fn vue_project(text: &str) -> bool {
    // ponytail: substring test can match a string outside dependencies.
    text.contains("\"vue\"")
}

/// A server that has taken nothing of a message for this long is stuck: it is replaced on the next call.
/// Twice the longest call, because a busy server with one thread reads nothing while it works.
const STUCK: Duration = Duration::from_secs(120);
/// How long rust-analyzer may say that it has not read a file that it was told of.
const UNREAD: Duration = Duration::from_secs(3);
/// Bytes that may wait for a server that does not read.
const QUEUE_LIMIT: usize = 64 * 1024 * 1024;

/// The messages on their way to one server. A thread of its own writes them, so that a server that
/// stops reading its input holds up no caller: a pipe takes only some kilobytes, and a write to a
/// full one has no deadline.
#[derive(Clone)]
struct Outbox {
    queue: mpsc::Sender<Vec<u8>>,
    /// When the piece being written now was begun.
    writing: Arc<Mutex<Option<Instant>>>,
    /// Bytes in the queue, with the message being written.
    waiting: Arc<AtomicUsize>,
    dead: Arc<AtomicBool>,
}
impl Outbox {
    fn new(
        mut stdin: impl Write + Send + 'static,
        pending: Arc<Mutex<Pending>>,
        dead: Arc<AtomicBool>,
    ) -> Self {
        let (queue, messages) = mpsc::channel::<Vec<u8>>();
        let writing = Arc::new(Mutex::new(None));
        let waiting = Arc::new(AtomicUsize::new(0));
        let (progress, left, failed) = (writing.clone(), waiting.clone(), dead.clone());
        std::thread::spawn(move || {
            for message in messages {
                // In pieces, so that a large message to a slow server is seen to move.
                for piece in message.chunks(16 * 1024) {
                    *lock(&progress) = Some(Instant::now());
                    if stdin.write_all(piece).is_err() {
                        failed.store(true, Ordering::SeqCst);
                        lock(&pending).clear();
                        *lock(&progress) = None;
                        return;
                    }
                }
                let _ = stdin.flush();
                *lock(&progress) = None;
                left.fetch_sub(message.len(), Ordering::SeqCst);
            }
        });
        Self {
            queue,
            writing,
            waiting,
            dead,
        }
    }
    /// Never waits. The order of the calls is the order in which the server gets the messages.
    fn send(&self, value: &Value) -> Result<(), Error> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Error::Stopped);
        }
        let body = json::to_string(value);
        let message = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        // A message of any size may go to a server that has read all before it.
        let before = self.waiting.fetch_add(message.len(), Ordering::SeqCst);
        if before != 0 && before.saturating_add(message.len()) > QUEUE_LIMIT {
            self.waiting.fetch_sub(message.len(), Ordering::SeqCst);
            return Err(Error::Other(
                "the language server is not reading its input; call again".into(),
            ));
        }
        self.queue
            .send(message.into_bytes())
            .map_err(|_| Error::Stopped)
    }
    /// How long the server has taken nothing of what is being written.
    fn stalled(&self) -> Duration {
        lock(&self.writing).map_or(Duration::ZERO, |since| since.elapsed())
    }
}

fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let n = length
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
    if n > 64 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut buf = vec![0; n];
    reader.read_exact(&mut buf)?;
    let text = std::str::from_utf8(&buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8"))?;
    json::parse(text)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}
fn id_number(v: &Value) -> Option<u64> {
    if let Value::Num(n) = v
        && *n >= 0.0
        && n.fract() == 0.0
    {
        return Some(*n as u64);
    }
    None
}
fn folder(root: &Path) -> Value {
    obj(vec![
        ("uri", s(&uri(root))),
        (
            "name",
            s(&root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()),
        ),
    ])
}
/// Where Intelephense keeps its index (`storagePath`, `os.tmpdir()/intelephense` by default)
/// and its other state (`globalStoragePath`, `~/intelephense` by default): under the tocapu
/// home, so that nothing lands in the project or in the user's home directory.
fn intelephense_cache(home: &Path) -> (PathBuf, PathBuf) {
    let base = home.join("cache").join("intelephense");
    let global = base.join("global");
    let _ = std::fs::create_dir_all(&global);
    (base, global)
}
fn initialization_options(
    language: lang::Lang,
    root: &Path,
    home: &Path,
    command: &lang::ServerCommand,
) -> Value {
    let bool_true = || Value::Bool(true);
    match language {
        lang::Lang::Rust => {
            // The user can turn off what runs code of the project (DESIGN §6.4).
            let run_code = lang::config_flag(home, "rust.run_build_code") != Some(false);
            let enable = |on: bool| obj(vec![("enable", Value::Bool(on))]);
            obj(vec![
                ("files", obj(vec![("watcher", s("client"))])),
                (
                    "workspace",
                    obj(vec![(
                        "symbol",
                        obj(vec![("search", obj(vec![("kind", s("all_symbols"))]))]),
                    )]),
                ),
                ("checkOnSave", Value::Bool(run_code)),
                ("cargo", obj(vec![("buildScripts", enable(run_code))])),
                ("procMacro", enable(run_code)),
                ("cachePriming", enable(false)),
            ])
        }
        lang::Lang::Go => obj(vec![("symbolScope", s("workspace"))]),
        lang::Lang::TypeScript => {
            let mut ts = vec![("useSyntaxServer", s("never"))];
            if let Some(path) = &command.tsserver {
                ts.push(("path", s(&path.to_string_lossy())));
            }
            let mut options = vec![
                ("tsserver", obj(ts)),
                ("disableAutomaticTypingAcquisition", Value::Bool(true)),
            ];
            if std::fs::read_to_string(root.join("package.json")).is_ok_and(|s| vue_project(&s))
                && let Some(package) = lang::vue_package(home)
            {
                options.push((
                    "plugins",
                    array(vec![obj(vec![
                        ("name", s("@vue/typescript-plugin")),
                        ("location", s(&package.to_string_lossy())),
                        ("languages", array(vec![s("vue")])),
                    ])]),
                ));
            }
            obj(options)
        }
        lang::Lang::Vue => obj(vec![(
            "typescript",
            obj(vec![(
                "tsdk",
                s(&command
                    .tsserver
                    .as_ref()
                    .and_then(|p| p.parent())
                    .unwrap_or(Path::new(""))
                    .to_string_lossy()),
            )]),
        )]),
        lang::Lang::Cpp => obj(vec![("clangdFileStatus", bool_true())]),
        lang::Lang::Php => {
            let (storage, global) = intelephense_cache(home);
            obj(vec![
                ("storagePath", s(&storage.to_string_lossy())),
                ("globalStoragePath", s(&global.to_string_lossy())),
            ])
        }
        lang::Lang::Python
        | lang::Lang::Kotlin
        | lang::Lang::Swift
        | lang::Lang::Dart
        | lang::Lang::Bash => Value::Null,
    }
}
/// `python` is the interpreter to give to basedpyright (see `python.rs`).
fn server_reply(
    method: &str,
    params: Option<&Value>,
    root: &Path,
    python: Option<&Path>,
) -> Result<Value, ()> {
    match method {
        "workspace/configuration" => Ok(array(
            params
                .and_then(|v| v.get("items"))
                .and_then(Value::as_array)
                .unwrap_or(&[])
                .iter()
                .map(|item| match (item.str_at("section"), python) {
                    (Some("gopls"), _) => obj(vec![("symbolScope", s("workspace"))]),
                    (Some("python"), Some(program)) => {
                        obj(vec![("pythonPath", s(&program.to_string_lossy()))])
                    }
                    (Some("bashIde"), _) => {
                        // bash-language-server (5.6) starts `shellcheck` and `shfmt` by their
                        // names, with the project as the working folder: it gets the shellcheck
                        // tocapu found on the user's PATH, by its absolute path, or none (the
                        // shellcheck of a project folder would otherwise run on Windows, where
                        // a name is looked up in the working folder first). `shfmt` serves
                        // formatting only, which tocapu does not ask for, and the explainshell
                        // service, to which hover sends the command line, is off.
                        let shellcheck = lang::shellcheck();
                        obj(vec![
                            (
                                "shellcheckPath",
                                shellcheck
                                    .as_deref()
                                    .map_or_else(|| s(""), |p| s(&p.to_string_lossy())),
                            ),
                            ("shfmt", obj(vec![("path", s(""))])),
                        ])
                    }
                    (Some("intelephense"), _) => {
                        // Intelephense (1.14.4) diagnoses an open or changed document 1 s after
                        // the last change by default; set to run on save it diagnoses at once
                        // when told of a save, and every other open document with it (measured:
                        // 7 to 90 ms). The tools tell it of a save after the texts they send
                        // for PHP files whose diagnostics they wait for.
                        obj(vec![("diagnostics", obj(vec![("run", s("onSave"))]))])
                    }
                    _ => Value::Null,
                })
                .collect(),
        )),
        "workspace/applyEdit" => Ok(obj(vec![("applied", Value::Bool(false))])),
        "workspace/workspaceFolders" => Ok(array(vec![folder(root)])),
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest" => Ok(Value::Null),
        _ if method.ends_with("/refresh") => Ok(Value::Null),
        _ => Err(()),
    }
}
/// A server published the diagnostics of `path`. Intelephense (1.14.4) keeps the diagnostics
/// of 50 documents (its DiagnosticStore, MAX_DOCUMENTS) and, when it drops the oldest for a
/// newly diagnosed one, publishes an empty set with `isClear` for it: not a diagnosis
/// (measured: with 64 documents open, a file's real errors were replaced by it). The last
/// real push stands; the server diagnoses the file again when that is not current
/// (tools::intelephense_edit).
fn diagnostics_pushed(st: &mut State, path: &Path, params: &Value) {
    if params.get("isClear") == Some(&Value::Bool(true)) {
        return;
    }
    *st.diagnostic_pushes.entry(path.to_path_buf()).or_default() += 1;
    let now = Instant::now();
    st.diagnostic_push_at.insert(path.to_path_buf(), now);
    // Intelephense diagnoses a document only after reading its own symbols (its `inferTypes`
    // before `MasterDiagnosticsVisitor`), so a push also says they stand for the text sent
    // last.
    st.symbols_at.insert(path.to_path_buf(), now);
    let definitions = st.definitions;
    st.diagnosed_with.insert(path.to_path_buf(), definitions);
    if let Some(Value::Num(v)) = params.get("version") {
        st.diagnostic_versions.insert(path.to_path_buf(), *v as u64);
    }
    if let Some(items) = params.get("diagnostics").and_then(Value::as_array) {
        st.diagnostics.insert(path.to_path_buf(), items.to_vec());
    }
}
fn reader(
    stdout: impl Read,
    out: Outbox,
    pending: Arc<Mutex<Pending>>,
    state: Arc<Mutex<State>>,
    dead: Arc<AtomicBool>,
    context: (PathBuf, lang::Lang, Option<PathBuf>),
    relay: Arc<Mutex<Option<Relay>>>,
) {
    let (root, language, python) = context;
    let mut reader = BufReader::new(stdout);
    while let Ok(Some(msg)) = read_message(&mut reader) {
        if let Some(method) = msg.str_at("method") {
            if let Some(id) = msg.get("id") {
                lock(&state).requests.insert(method.to_string());
                if language == lang::Lang::Rust && method == "client/registerCapability" {
                    let folders = registered_folders(msg.get("params").unwrap_or(&Value::Null));
                    // Before the answer: the server reads these files next.
                    let files = stamps(&folders, language);
                    if !folders.is_empty() {
                        let mut st = lock(&state);
                        st.folders = folders;
                        st.folder_files = files;
                    }
                }
                let answer = match server_reply(method, msg.get("params"), &root, python.as_deref())
                {
                    Ok(v) => obj(vec![
                        ("jsonrpc", s("2.0")),
                        ("id", id.clone()),
                        ("result", v),
                    ]),
                    Err(()) => obj(vec![
                        ("jsonrpc", s("2.0")),
                        ("id", id.clone()),
                        (
                            "error",
                            obj(vec![
                                ("code", Value::Num(-32601.0)),
                                ("message", s("Method not found")),
                            ]),
                        ),
                    ]),
                };
                let _ = out.send(&answer);
            } else if let Some(params) = msg.get("params") {
                if method == "tsserver/request" {
                    for (id, command, args) in relay_triples(params) {
                        let relay = lock(&relay).clone();
                        let out = out.clone();
                        std::thread::spawn(move || {
                            let body = relay
                                .and_then(|f| f(&command, &args))
                                .unwrap_or(Value::Null);
                            let _ = out.send(&obj(vec![
                                ("jsonrpc", s("2.0")),
                                ("method", s("tsserver/response")),
                                ("params", relay_response(id, body)),
                            ]));
                        });
                    }
                    continue;
                }
                let mut st = lock(&state);
                match method {
                    // basedpyright says "Found 83 source files" once its file list exists;
                    // before that workspace/symbol answers an empty list (probed 2026-12-14)
                    "window/logMessage"
                        if params
                            .str_at("message")
                            .is_some_and(|m| m.contains("ource file")) =>
                    {
                        st.quiescent = true;
                        // It says so again when it has taken in a new or a deleted file.
                        st.index_expected = None;
                    }
                    // Intelephense (1.14.4) logs this for every folder right after
                    // `initialized`; `indexingStarted` follows at once when the search finds
                    // a file to index, and nothing does when the stored state covers all.
                    "window/logMessage"
                        if language == lang::Lang::Php
                            && params
                                .str_at("message")
                                .is_some_and(|m| m.ends_with("for files to index.")) =>
                    {
                        st.index_searched_at = Some(Instant::now());
                    }
                    // bash-language-server (5.6) reports its one pass over the project, which
                    // resolves `source`, only in the log; a `source` it cannot follow as well.
                    "window/logMessage" if language == lang::Lang::Bash => {
                        let message = params.str_at("message").unwrap_or("");
                        if message.contains("BackgroundAnalysis: Completed") {
                            st.quiescent = true;
                        } else if message.contains("ShellCheck: disabling linting") {
                            st.shellcheck_missing = true;
                        } else if message.contains("non-constant source not supported")
                            && let Some(path) = message
                                .split("file://")
                                .nth(1)
                                .and_then(|rest| rest.split(" line").next())
                                .and_then(|u| decode_file_uri(&format!("file://{u}")))
                        {
                            st.source_gaps.insert(path);
                        }
                    }
                    "window/showMessage" if language == lang::Lang::Kotlin => {
                        if let Some(problem) = kotlin_import_error(params) {
                            st.kotlin_import = Some(Some(problem));
                            st.kotlin_importing = false;
                        }
                    }
                    "intellij/workspaceImportState" => match kotlin_import_state(params) {
                        Some(problem) => {
                            st.kotlin_import = Some(problem);
                            st.kotlin_importing = false;
                        }
                        None => st.kotlin_importing = true,
                    },
                    "experimental/serverStatus" => {
                        st.quiescent = matches!(params.get("quiescent"), Some(Value::Bool(true)));
                        st.health = params.str_at("health").unwrap_or("").into();
                        st.message = params.str_at("message").unwrap_or("").into();
                    }
                    "$/progress" => {
                        let old = st.flycheck;
                        st.flycheck = flycheck_transition(old, params, &mut st.flycheck_tokens);
                        if let Some(v) = params.get("value") {
                            if let Some(token) = params.str_at("token") {
                                // Dart's analysis shows as the `ANALYZING` token (probed 3.14).
                                let run = token == "backgroundIndexProgress"
                                    || (language == lang::Lang::Dart && token == "ANALYZING")
                                    || token.starts_with("indexing.")
                                    || token.starts_with("package-reloading.");
                                match v.str_at("kind") {
                                    Some("begin") => {
                                        st.progress_tokens.insert(token.to_owned());
                                        if run {
                                            st.index_run_started();
                                        }
                                    }
                                    Some("end") => {
                                        st.progress_tokens.remove(token);
                                        if run {
                                            st.index_run_ended();
                                        }
                                    }
                                    _ => (),
                                }
                            }
                            let title = v.str_at("title").unwrap_or("");
                            let message = v.str_at("message").unwrap_or("");
                            if !title.is_empty() || !message.is_empty() {
                                st.progress = [title, message]
                                    .into_iter()
                                    .filter(|x| !x.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(": ");
                            }
                        }
                    }
                    // Intelephense (1.14.4) sends these around every index run, the first
                    // one right after `initialized`; references before the end miss files.
                    "indexingStarted" => st.index_run_started(),
                    "indexingEnded" => st.index_run_ended(),
                    // Older analysis servers report `$/analyzerStatus` ({isAnalyzing}) instead
                    // of the `$/progress` token below; either way references wait for the end.
                    "$/analyzerStatus" if language == lang::Lang::Dart => {
                        if params.get("isAnalyzing") == Some(&Value::Bool(true)) {
                            st.index_run_started();
                        } else {
                            st.index_run_ended();
                        }
                    }
                    "textDocument/clangd.fileStatus" => {
                        if let Some(path) = params
                            .str_at("uri")
                            .and_then(decode_file_uri)
                            .and_then(|p| crate::tools::canonical(&p).ok())
                        {
                            if params.str_at("state") == Some("idle") {
                                st.busy_files.remove(&path);
                            } else {
                                st.busy_files.insert(path);
                            }
                        }
                    }
                    "textDocument/publishDiagnostics" => {
                        if let Some(path) = params
                            .str_at("uri")
                            .and_then(decode_file_uri)
                            .and_then(|p| crate::tools::canonical(&p).ok())
                        {
                            diagnostics_pushed(&mut st, &path, params);
                        }
                    }
                    _ => (),
                }
            }
        } else if let Some(id) = msg.get("id").and_then(id_number)
            && let Some(tx) = lock(&pending).remove(&id)
        {
            let _ = tx.send(msg);
        }
    }
    dead.store(true, Ordering::SeqCst);
    lock(&pending).clear();
}
impl Client {
    pub fn start(
        root: &Path,
        home: &Path,
        language: lang::Lang,
        deadline: Instant,
        command: lang::ServerCommand,
        index: Option<Arc<crate::swift::Index>>,
        stopping: &AtomicBool,
    ) -> Result<Arc<Self>, Error> {
        // With an index of its own, sourcekit-lsp is started on the index folder, which
        // holds the compilation database; the project root stays the one watched.
        let owned = index.as_ref().map(|i| i.workspace());
        let workspace = owned.as_deref().unwrap_or(root);
        let mut hash = 0xcbf29ce484222325u64;
        for b in root.to_string_lossy().bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
        std::fs::create_dir_all(home.join("logs")).map_err(|e| Error::Other(e.to_string()))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(
                home.join("logs")
                    .join(format!("{}-{hash:016x}.log", language.name())),
            )
            .map_err(|e| Error::Other(e.to_string()))?;
        if matches!(language, lang::Lang::TypeScript | lang::Lang::Vue) && !command.env.is_empty() {
            lang::write_node_guard(home).map_err(Error::Other)?;
        }
        let swift = (language == lang::Lang::Swift).then(|| crate::confine::Swift::new(root, home));
        if let Some(swift) = &swift {
            swift.check_root().map_err(Error::Other)?;
        }
        #[cfg(any(target_os = "macos", windows))]
        let command = if language == lang::Lang::Cpp {
            crate::confine::clangd(command, root, home).map_err(Error::Other)?
        } else {
            command
        };
        let mut cmd = Command::new(&command.program);
        cmd.args(&command.args);
        cmd.envs(command.env.iter().map(|(k, v)| (k, v)));
        let python = command
            .env
            .iter()
            .any(|(key, _)| *key == crate::python::ENV)
            .then(crate::daemon::program)
            .transpose()
            .map_err(|e| Error::Other(e.to_string()))?;
        cmd.current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log));
        lang::no_window(&mut cmd);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // Before the server reads them: a change from here on is reported to it.
        let before = if watches(language) {
            stamps([&root.to_path_buf()], language)
        } else {
            HashMap::new()
        };
        let spawned = Instant::now();
        #[cfg(windows)]
        let (mut child, job) = if language == lang::Lang::Cpp
            && !crate::confine::clangd_is_free(home)
        {
            let (child, job) = spawn_alone(&mut cmd, home).map_err(|e| {
                    Error::Other(format!(
                        "clangd was not started: it could not be kept from starting programs of the project ({e}). For projects you trust, write `cpp.use_project_tools = true` in {}",
                        home.join("config").display()
                    ))
                })?;
            (child, Some(job))
        } else {
            let child = cmd.spawn().map_err(|e| Error::Other(e.to_string()))?;
            let job = Job::attach(&child, home, None);
            (child, job)
        };
        #[cfg(not(windows))]
        let mut child = cmd.spawn().map_err(|e| Error::Other(e.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Other("server stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Other("server stdout unavailable".into()))?;
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let state = Arc::new(Mutex::new(State::default()));
        let dead = Arc::new(AtomicBool::new(false));
        let out = Outbox::new(stdin, pending.clone(), dead.clone());
        let relay = Arc::new(Mutex::new(None));
        {
            let (o, p, s, d, r) = (
                out.clone(),
                pending.clone(),
                state.clone(),
                dead.clone(),
                workspace.to_path_buf(),
            );
            let relay = relay.clone();
            std::thread::spawn(move || reader(stdout, o, p, s, d, (r, language, python), relay));
        }
        let c = Arc::new(Self {
            language,
            swift,
            child: Mutex::new(child),
            #[cfg(windows)]
            job: Mutex::new(job),
            out,
            pending,
            state,
            dead,
            next: AtomicU64::new(1),
            docs: Mutex::new(HashMap::new()),
            doc_clock: AtomicU64::new(0),
            encoding: Mutex::new("utf-16".into()),
            spawned,
            initialized: Mutex::new(Duration::ZERO),
            // What the files looked like when the server started (`before`): the first
            // comparison announces what changed since then, not the whole project.
            watched: Mutex::new((root.to_path_buf(), before)),
            index,
            restart_pending: AtomicBool::new(false),
            index_required: matches!(
                language,
                lang::Lang::Swift | lang::Lang::Php | lang::Lang::Dart
            ) || language == lang::Lang::Cpp
                && [
                    "compile_commands.json",
                    "build/compile_commands.json",
                    "compile_flags.txt",
                ]
                .iter()
                .any(|p| root.join(p).is_file()),
            rename_provider: AtomicBool::new(false),
            implementation_provider: AtomicBool::new(false),
            save_support: AtomicBool::new(true),
            unread: Mutex::new((Instant::now(), HashMap::new())),
            relay,
        });
        if language == lang::Lang::Dart {
            // The Dart server analyses right after `initialized`; references before that
            // miss files, so an index run is expected to be seen. Intelephense's run at
            // start is seen by its log line and its notifications (`wait_loaded`), since
            // it runs only when a file changed since its stored state.
            lock(&c.state).index_expected = Some(spawned);
        }
        let bool_true = || Value::Bool(true);
        let params = obj(vec![
            ("processId", number(u64::from(std::process::id()))),
            ("rootUri", s(&uri(workspace))),
            ("workspaceFolders", array(vec![folder(workspace)])),
            (
                "capabilities",
                obj(vec![
                    (
                        "general",
                        obj(vec![(
                            "positionEncodings",
                            array(vec![s("utf-8"), s("utf-16")]),
                        )]),
                    ),
                    (
                        "experimental",
                        obj(vec![("serverStatusNotification", bool_true())]),
                    ),
                    ("window", obj(vec![("workDoneProgress", bool_true())])),
                    (
                        "workspace",
                        obj(vec![
                            ("configuration", bool_true()),
                            (
                                "didChangeWatchedFiles",
                                obj(vec![("dynamicRegistration", bool_true())]),
                            ),
                            (
                                "workspaceEdit",
                                obj(vec![
                                    ("documentChanges", bool_true()),
                                    ("failureHandling", s("abort")),
                                ]),
                            ),
                        ]),
                    ),
                    (
                        "textDocument",
                        obj(vec![
                            (
                                "documentSymbol",
                                obj(vec![("hierarchicalDocumentSymbolSupport", bool_true())]),
                            ),
                            ("rename", obj(vec![("prepareSupport", bool_true())])),
                            (
                                "publishDiagnostics",
                                obj(vec![("versionSupport", bool_true())]),
                            ),
                            (
                                "diagnostic",
                                obj(vec![("dynamicRegistration", bool_true())]),
                            ),
                        ]),
                    ),
                ]),
            ),
            (
                "initializationOptions",
                initialization_options(language, root, home, &command),
            ),
        ]);
        let timeout = deadline.saturating_duration_since(Instant::now());
        // A server can take minutes to start; `tocapu stop` does not wait for that.
        let result = c.request_unless(stopping, "initialize", params, timeout)?;
        *lock(&c.initialized) = spawned.elapsed();
        if let Some(enc) = result
            .get("capabilities")
            .and_then(|v| v.str_at("positionEncoding"))
        {
            *lock(&c.encoding) = enc.into();
        }
        // `false` is how the free Intelephense says it (probed 1.14.4).
        let offers = |name: &str| {
            matches!(
                result.get("capabilities").and_then(|v| v.get(name)),
                Some(Value::Obj(_) | Value::Bool(true))
            )
        };
        c.rename_provider
            .store(offers("renameProvider"), Ordering::SeqCst);
        c.implementation_provider
            .store(offers("implementationProvider"), Ordering::SeqCst);
        // The Dart server (3.14) takes no didSave and shows "Unknown method" for one.
        // Intelephense declares no save support and takes `didSave` (measured on 1.14.4):
        // with diagnostics.run onSave it is what makes a document diagnosed at once.
        let mut save_support = matches!(
            result
                .get("capabilities")
                .and_then(|v| v.get("textDocumentSync"))
                .and_then(|v| v.get("save")),
            Some(Value::Obj(_) | Value::Bool(true))
        );
        if language == lang::Lang::Php {
            save_support = true;
        }
        c.save_support.store(save_support, Ordering::SeqCst);
        c.notify("initialized", obj(vec![]))?;
        Ok(c)
    }
    /// Why a reference search on this server would miss uses: kotlin-lsp has no
    /// project model when its build import failed or found no build system.
    pub fn model_problem(&self) -> Option<String> {
        if let Some(index) = &self.index
            && let Some(why) = index.problem()
        {
            return Some(format!(
                "{}'s index of {} could not be built ({why}), so it would miss uses; references and rename are refused. symbols, find_symbol and edits still work; fix the toolchain (xcode-select) or search the text",
                self.language.display(),
                index.root().display()
            ));
        }
        let problem = lock(&self.state).kotlin_import.clone()??;
        Some(format!(
            "{} has no project model here ({problem}), so it would miss uses; references and rename are refused. Make the build import (a JDK the build accepts, its plugins reachable), or search the text",
            self.language.display()
        ))
    }
    /// Brings tocapu's own Swift index (if there is one) in line with the files on disk,
    /// so that the server answers from the new units. `Err` when that did not finish.
    pub fn refresh_index(&self, deadline: Instant) -> Result<(), String> {
        let Some(index) = &self.index else {
            return Ok(());
        };
        let changed = index.refresh(deadline)?;
        self.database_changed(changed);
        self.settle_new_units(deadline.min(Instant::now() + Duration::from_secs(20)));
        Ok(())
    }
    pub fn stop_indexing(&self) {
        if let Some(index) = &self.index {
            index.stop();
        }
    }
    /// Tells the server of files that were added, removed or moved to another target, without
    /// waiting for the index: diagnostics need no more.
    pub fn refresh_database(&self) {
        if let Some(index) = &self.index {
            // Why it could not be written is what `references` says.
            self.database_changed(index.refresh_database().unwrap_or(false));
        }
    }
    fn database_changed(&self, changed: bool) {
        if let Some(index) = &self.index
            && changed
        {
            // The server caches the database by its modification date; this makes sure.
            let _ = self.notify(
                "workspace/didChangeWatchedFiles",
                obj(vec![(
                    "changes",
                    array(vec![obj(vec![
                        ("uri", s(&uri(&index.database()))),
                        ("type", number(2)),
                    ])]),
                )]),
            );
        }
    }
    /// Waits for the server to import the units written since its last one, if any.
    pub fn settle_new_units(&self, deadline: Instant) {
        if self
            .index
            .as_ref()
            .is_some_and(|index| index.settle_needed())
        {
            self.settle_index(deadline);
        }
    }
    /// indexstore-db imports the units swiftc wrote on a background queue, so the first
    /// answers after a build can be partial (seen: 23 of 52 references). Asks for symbols
    /// until two answers 300 ms apart have the same size, or the deadline passes.
    pub fn settle_index(&self, deadline: Instant) {
        std::thread::sleep(Duration::from_millis(400));
        let mut last: Option<usize> = None;
        let mut changed = Instant::now();
        while Instant::now() < deadline {
            let found = self.request(
                "workspace/symbol",
                obj(vec![("query", s("ing"))]),
                deadline.saturating_duration_since(Instant::now()),
            );
            let Ok(Value::Arr(found)) = found else {
                return;
            };
            match last {
                Some(n) if n == found.len() => {
                    if changed.elapsed() >= Duration::from_millis(300) {
                        return;
                    }
                }
                _ => {
                    last = Some(found.len());
                    changed = Instant::now();
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    /// After tocapu's own write: index the changed files in the background, so that the
    /// next call does not have to.
    pub fn reindex_later(self: &Arc<Self>) {
        if self.index.is_some() {
            let client = Arc::clone(self);
            std::thread::spawn(move || {
                let _ = client.refresh_index(Instant::now() + Duration::from_secs(120));
            });
        }
    }
    pub fn alive(&self) -> bool {
        !self.dead.load(Ordering::SeqCst)
            && !self.stuck()
            && lock(&self.child).try_wait().is_ok_and(|s| s.is_none())
    }
    /// The process runs, but no longer reads what it is sent.
    pub fn stuck(&self) -> bool {
        self.out.stalled() >= STUCK
    }
    pub fn set_relay(&self, relay: Relay) {
        *lock(&self.relay) = Some(relay);
    }
    pub fn notify(&self, method: &str, params: Value) -> Result<(), Error> {
        self.out.send(&obj(vec![
            ("jsonrpc", s("2.0")),
            ("method", s(method)),
            ("params", params),
        ]))
    }
    pub fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, Error> {
        self.request_unless(&AtomicBool::new(false), method, params, timeout)
    }
    /// Gives up as soon as `stopping` is set.
    fn request_unless(
        &self,
        stopping: &AtomicBool,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Error> {
        if !self.alive() {
            return Err(Error::Stopped);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(id, tx);
        // Sent after the id is in `pending`: a server that dies meanwhile is seen here or empties the map.
        if let Err(e) = self.out.send(&obj(vec![
            ("jsonrpc", s("2.0")),
            ("id", number(id)),
            ("method", s(method)),
            ("params", params),
        ])) {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        let end = Instant::now() + timeout;
        let answer = loop {
            let left = end.saturating_duration_since(Instant::now());
            let answer = rx.recv_timeout(left.min(Duration::from_millis(100)));
            if answer != Err(mpsc::RecvTimeoutError::Timeout)
                || left.is_zero()
                || stopping.load(Ordering::SeqCst)
            {
                break answer;
            }
        };
        match answer {
            Ok(msg) => {
                if let Some(err) = msg.get("error") {
                    let code = match err.get("code") {
                        Some(Value::Num(n)) => *n as i64,
                        _ => 0,
                    };
                    Err(Error::Rpc(
                        code,
                        err.str_at("message").unwrap_or("unknown error").into(),
                    ))
                } else {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                let _ = self.notify("$/cancelRequest", obj(vec![("id", number(id))]));
                Err(Error::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Stopped),
        }
    }
    pub fn rename_request(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, Error> {
        for attempt in 0..=3 {
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Err(Error::Timeout);
            }
            let result = self.request(method, params.clone(), timeout);
            if matches!(result, Err(Error::Rpc(-32801 | -32802, _))) && attempt < 3 {
                let pause = Duration::from_millis(200);
                if deadline.saturating_duration_since(Instant::now()) < pause {
                    return Err(Error::Timeout);
                }
                std::thread::sleep(pause);
            } else {
                return result;
            }
        }
        Err(Error::Timeout)
    }
    pub fn open(&self, path: &Path, text: &str) -> Result<bool, Error> {
        if let Some(swift) = &self.swift {
            swift.check_file(path).map_err(Error::Other)?;
        }
        let mut docs = lock(&self.docs);
        let uri = s(&uri(path));
        let used = self.doc_clock.fetch_add(1, Ordering::Relaxed);
        if let Some((version, old, last_used, sent_at)) = docs.get_mut(path) {
            *last_used = used;
            if old != text {
                *sent_at = Instant::now();
                *version += 1;
                self.notify(
                    "textDocument/didChange",
                    obj(vec![
                        (
                            "textDocument",
                            obj(vec![("uri", uri), ("version", number(*version))]),
                        ),
                        ("contentChanges", array(vec![obj(vec![("text", s(text))])])),
                    ]),
                )?;
                *old = text.into();
                // Intelephense keeps the symbols it read before (its `applyChanges` sets
                // the tree state to 1 and reads nothing): they count as stale until an
                // outline request, or a diagnosis of the file, reads them again.
                self.definitions_changed(None, Instant::now());
                return Ok(true);
            }
            return Ok(false);
        } else {
            if docs.len() >= 64
                && let Some(oldest) = docs.iter().min_by_key(|(_, v)| v.2).map(|(p, _)| p.clone())
            {
                self.notify(
                    "textDocument/didClose",
                    obj(vec![(
                        "textDocument",
                        obj(vec![("uri", s(&self::uri(&oldest)))]),
                    )]),
                )?;
                docs.remove(&oldest);
                lock(&self.state).symbols_at.remove(&oldest);
                self.definitions_changed(None, Instant::now());
            }
            let sent_at = Instant::now();
            self.notify(
                "textDocument/didOpen",
                obj(vec![(
                    "textDocument",
                    obj(vec![
                        ("uri", uri),
                        ("languageId", s(self.language.language_id(path))),
                        ("version", number(1)),
                        ("text", s(text)),
                    ]),
                )]),
            )?;
            docs.insert(path.to_path_buf(), (1, text.into(), used, sent_at));
            // Intelephense reads the symbols of a document when it is opened (its `open`).
            self.definitions_changed(Some(path), sent_at);
        }
        Ok(true)
    }
    /// A text the server was given (`path` with its symbols read at `at`, as at an open) or
    /// lost, or a file change it was told of: what a diagnosis resolves names against.
    fn definitions_changed(&self, path: Option<&Path>, at: Instant) {
        let mut st = lock(&self.state);
        st.definitions += 1;
        if let Some(path) = path {
            st.symbols_at.insert(path.to_path_buf(), at);
        }
    }
    /// Intelephense: sends the text of an open document again, unchanged. The server parses
    /// it again and forgets its diagnosis (its `applyChanges`: tree state 1), so the next
    /// save (Client::saved) diagnoses it afresh; a save alone would return the one it holds.
    pub fn touch(&self, path: &Path) -> Result<(), Error> {
        let mut docs = lock(&self.docs);
        let Some((version, text, _, sent_at)) = docs.get_mut(path) else {
            return Err(Error::Other("not open".into()));
        };
        *version += 1;
        *sent_at = Instant::now();
        self.notify(
            "textDocument/didChange",
            obj(vec![
                (
                    "textDocument",
                    obj(vec![("uri", s(&uri(path))), ("version", number(*version))]),
                ),
                ("contentChanges", array(vec![obj(vec![("text", s(text))])])),
            ]),
        )?;
        self.definitions_changed(None, Instant::now());
        Ok(())
    }
    /// Intelephense: makes the server read the symbols of every open document whose text it
    /// has not read since that text was sent (its `readSymbols`, by an outline request:
    /// `sync_open` and the rename tools call this before a save diagnoses the open documents
    /// together). `skip` is diagnosed right after anyway. Returns how many were asked; a
    /// document whose outline failed is asked again next time.
    pub fn take_symbols(&self, deadline: Instant, skip: Option<&Path>) -> usize {
        if self.language != lang::Lang::Php {
            return 0;
        }
        let stale: Vec<PathBuf> = {
            let docs = lock(&self.docs);
            let st = lock(&self.state);
            docs.iter()
                .filter(|(p, (_, _, _, sent_at))| {
                    Some(p.as_path()) != skip && st.symbols_at.get(*p).is_none_or(|t| t < sent_at)
                })
                .map(|(p, _)| p.clone())
                .collect()
        };
        let mut asked = 0;
        for path in stale {
            if self.symbols(&path, deadline).is_ok() {
                asked += 1;
            }
        }
        asked
    }
    /// When the text of this open document was last sent.
    pub fn sent_at(&self, path: &Path) -> Option<Instant> {
        lock(&self.docs).get(path).map(|d| d.3)
    }
    /// Version of the text last sent for this file.
    pub fn version(&self, path: &Path) -> Option<u64> {
        lock(&self.docs).get(path).map(|d| d.0)
    }
    /// Tells the server a file was written, to the servers that take the notice.
    pub fn saved(&self, path: &Path) {
        if !self.save_support.load(Ordering::SeqCst) {
            return;
        }
        let doc = obj(vec![("uri", s(&uri(path)))]);
        let _ = self.notify("textDocument/didSave", obj(vec![("textDocument", doc)]));
    }
    pub fn has_open_documents(&self) -> bool {
        !lock(&self.docs).is_empty()
    }
    /// A file tocapu renamed on the disk itself (PHP: the file of a class-like, §3.7 step
    /// 8). The old document is closed, the server is told of the deletion and of the new
    /// file as for a rename by another program, and the index run that follows is waited
    /// for. Intelephense indexes no open document (its `isDocumentOpen` check in the
    /// handler), so the new file is opened, with `text`, only after the run, and only if
    /// the old one was open. The snapshot of `outside_changes` is brought up to date
    /// first, so the move is not announced twice.
    pub fn file_moved(
        &self,
        old: &Path,
        new: &Path,
        text: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        let was_open = {
            let mut docs = lock(&self.docs);
            if docs.remove(old).is_some() {
                self.notify(
                    "textDocument/didClose",
                    obj(vec![("textDocument", obj(vec![("uri", s(&uri(old)))]))]),
                )
                .map_err(|e| e.to_string())?;
                lock(&self.state).symbols_at.remove(old);
                self.definitions_changed(None, Instant::now());
                true
            } else {
                false
            }
        };
        {
            let mut watched = lock(&self.watched);
            watched.1.remove(old);
            if let Ok(meta) = std::fs::metadata(new)
                && let Ok(time) = meta.modified()
            {
                watched.1.insert(new.to_path_buf(), (time, meta.len()));
            }
        }
        let event =
            |path: &Path, kind: u64| obj(vec![("uri", s(&uri(path))), ("type", number(kind))]);
        // Deleted 3 first: the new name may differ from the old one in case only.
        self.notify(
            "workspace/didChangeWatchedFiles",
            obj(vec![("changes", array(vec![event(old, 3), event(new, 1)]))]),
        )
        .map_err(|e| e.to_string())?;
        // The index run that follows changes what the open documents resolve names to.
        self.definitions_changed(None, Instant::now());
        lock(&self.state).index_expected = Some(Instant::now());
        self.wait_loaded(deadline)?;
        if was_open {
            self.open(new, text).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    /// Tells a server that does not see itself which files other programs created, changed or
    /// deleted since the last call (`watches`), by modification time and length. gopls,
    /// sourcekit-lsp and basedpyright keep the old text of a closed file until the client says
    /// so (the first two watch nothing themselves; basedpyright sees a change but not a new
    /// file); Intelephense and bash-language-server see no file another program created,
    /// changed or deleted after they started: such a file stays missing from their answers, or
    /// stays in them after its deletion, until the client says so (bash-language-server: until
    /// it is opened to the server again). The Dart server watches the files itself (measured).
    // ponytail: walks the project on each call (143 files here: under a millisecond of stat
    // calls per file); keep a watcher thread if a project is large enough to notice.
    fn outside_changes(&self) {
        if !watches(self.language) {
            return;
        }
        let mut watched = lock(&self.watched);
        let (folders, files) = {
            let mut st = lock(&self.state);
            (st.folders.clone(), std::mem::take(&mut st.folder_files))
        };
        for (path, stamp) in files {
            watched.1.entry(path).or_insert(stamp);
        }
        let now = stamps(std::iter::once(&watched.0).chain(&folders), self.language);
        let changes = changed_paths(&watched.1, &now);
        if !changes.is_empty() {
            let unread = if self.language == lang::Lang::Rust {
                self.closed_files(&changes)
            } else {
                Vec::new()
            };
            let new_or_gone = now.len() != watched.1.len()
                || now.keys().any(|path| !watched.1.contains_key(path));
            // Before the message: its answer may come at once.
            let run_expected = match self.language {
                lang::Lang::Swift => self.index.is_none(),
                lang::Lang::Python => new_or_gone,
                lang::Lang::Php => {
                    // Intelephense indexes what it is told (indexingStarted until
                    // indexingEnded, measured), except a change to a document tocapu has open:
                    // that it takes from the text sent (its `isDocumentOpen` check in the
                    // handler), so no run starts for it and none is waited for.
                    let open = lock(&self.docs);
                    changes
                        .iter()
                        .any(|(path, kind)| *kind != 2 || !open.contains_key(path))
                }
                _ => false,
            };
            if run_expected {
                lock(&self.state).index_expected = Some(Instant::now());
            }
            if self.language == lang::Lang::Bash {
                // bash-language-server (5.6) analyses what is opened to it and takes no
                // `workspace/didChangeWatchedFiles`, so a new or changed file is opened; one
                // deleted it keeps in its answers (nothing clears its map of parsed files), so
                // the server is started again before the next request (Tools::cross_file_client).
                for (path, kind) in &changes {
                    // A regular file below the root, at most 8 MB (tools::project_text).
                    if *kind != 3
                        && let Ok(text) = crate::tools::project_text(&watched.0, path)
                    {
                        let _ = self.open(path, &text);
                    }
                }
                if changes.iter().any(|(_, kind)| *kind == 3) {
                    self.restart_pending.store(true, Ordering::SeqCst);
                }
            } else {
                let told = self.notify(
                    "workspace/didChangeWatchedFiles",
                    obj(vec![("changes", array(changed_files(&changes)))]),
                );
                if told.is_err() {
                    // The old stamps stay, so the next call reports the same changes.
                    return;
                }
                if !unread.is_empty() {
                    let texts: Vec<_> = unread
                        .into_iter()
                        .map(|path| (server_text(&path), path))
                        .collect();
                    let mut unread = lock(&self.unread);
                    unread.0 = Instant::now();
                    unread
                        .1
                        .extend(texts.into_iter().map(|(text, path)| (path, text)));
                }
                if self.language == lang::Lang::Go {
                    if new_go_package(&watched.1, &now) {
                        self.reload_folder(&watched.0);
                    }
                    self.apply_watched(&watched.0, &now);
                }
            }
            if self.language == lang::Lang::Php {
                // The index run changes what the open documents resolve names to.
                self.definitions_changed(None, Instant::now());
            }
        }
        watched.1 = now;
    }
    /// The changed files that the server reads from the disk: not one that is open.
    fn closed_files(&self, changes: &[(PathBuf, u64)]) -> Vec<PathBuf> {
        let mut docs = lock(&self.docs);
        let mut closed = Vec::new();
        for (path, _) in changes {
            if docs.contains_key(path) {
                if path.exists() {
                    continue;
                }
                let doc = obj(vec![("uri", s(&uri(path)))]);
                let _ = self.notify("textDocument/didClose", obj(vec![("textDocument", doc)]));
                docs.remove(path);
            }
            closed.push(path.clone());
        }
        closed
    }
    /// Asks for the files that the server may not have read; `true`: none is left. Each is asked for,
    /// because one whose text is the same as before says nothing about the others.
    fn has_read_all(&self, deadline: Instant) -> bool {
        let files = lock(&self.unread).1.clone();
        let mut silent = false;
        for (path, text) in files {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.has_read(&path, text, left) {
                Some(true) => {
                    let mut unread = lock(&self.unread);
                    // Not if the server was told of it again meanwhile.
                    if unread.1.get(&path) == Some(&text) {
                        unread.1.remove(&path);
                        unread.0 = Instant::now();
                    }
                }
                Some(false) => {}
                None => silent = true,
            }
            if left.is_zero() {
                return false;
            }
        }
        let mut unread = lock(&self.unread);
        // A file that the server leaves out (`files.exclude`) is never read.
        if !silent && unread.0.elapsed() >= UNREAD {
            unread.1.clear();
        }
        unread.1.is_empty()
    }
    /// Whether the server has read this file since it was told of it. `None`: it gave no answer.
    fn has_read(&self, path: &Path, text: ServerText, timeout: Duration) -> Option<bool> {
        let answer = self.request(
            "rust-analyzer/viewFileText",
            obj(vec![("uri", s(&uri(path)))]),
            timeout,
        );
        let known = match answer {
            Ok(Value::Str(text)) => Some(text_hash(&text)),
            // A server that does not know this request.
            Err(Error::Rpc(-32601, _)) => return Some(true),
            Err(Error::Rpc(-32801, _)) => return Some(false),
            Err(Error::Rpc(..)) => None,
            Ok(_) => return Some(false),
            Err(_) => return None,
        };
        Some(known == text || known == server_text(path))
    }
    /// gopls 0.25 does not look for packages in a folder that it did not know. Taken out and put in
    /// again, the project is loaded anew inside gopls, and the next request waits for that (0.1 s; 1.4 s
    /// with 1,500 packages, measured).
    fn reload_folder(&self, root: &Path) {
        let folders = || array(vec![folder(root)]);
        let _ = self.notify(
            "workspace/didChangeWorkspaceFolders",
            obj(vec![(
                "event",
                obj(vec![("added", folders()), ("removed", folders())]),
            )]),
        );
    }
    /// gopls 0.25 puts such a message aside for a moment and would answer from the old text; any
    /// event of an editor makes it take the changes in first (`didModifyFiles` in its
    /// internal/server/text_synchronization.go).
    fn apply_watched(&self, root: &Path, files: &Stamps) {
        let docs = lock(&self.docs);
        if let Some(path) = docs.keys().next() {
            self.saved(path);
            return;
        }
        let source = files
            .keys()
            .filter(|path| path.extension().is_some_and(|ext| ext == "go"))
            // Not a link: it can lead out of the project or to a device that never ends.
            // A regular file below the root, at most 8 MB (tools::project_text).
            .find_map(|path| Some((path, crate::tools::project_text(root, path).ok()?)));
        if let Some((path, text)) = source {
            let uri = s(&uri(path));
            let _ = self.notify(
                "textDocument/didOpen",
                obj(vec![(
                    "textDocument",
                    obj(vec![
                        ("uri", uri.clone()),
                        ("languageId", s(self.language.language_id(path))),
                        ("version", number(1)),
                        ("text", s(&text)),
                    ]),
                )]),
            );
            let _ = self.notify(
                "textDocument/didClose",
                obj(vec![("textDocument", obj(vec![("uri", uri)]))]),
            );
        }
    }
    pub fn wait_loaded(&self, deadline: Instant) -> Result<(), String> {
        self.outside_changes();
        // The Swift index was built before the server started (src/swift.rs); the server
        // itself indexes nothing, so there is nothing to wait for.
        if self.index.is_some() {
            return Ok(());
        }
        let python = self.language == lang::Lang::Python;
        let kotlin = self.language == lang::Lang::Kotlin;
        // bash-language-server links `source`d files in one pass right after `initialized`;
        // a request answered before its log line misses every file but the open one.
        let bash = self.language == lang::Lang::Bash;
        if self.language != lang::Lang::Rust && !python && !kotlin && !bash && !self.index_required
        {
            return Ok(());
        }
        loop {
            let st = lock(&self.state);
            // kotlin-lsp answers references with an empty list until its build import and
            // the index after it end. A server that never sends the import state (older
            // builds import inside `initialize`) is taken as loaded 10 s after start once
            // no progress runs.
            if kotlin
                && st.progress_tokens.is_empty()
                && !st.kotlin_importing
                && (st.kotlin_import.is_some() || self.spawned.elapsed() >= Duration::from_secs(10))
            {
                return Ok(());
            }
            if self.index_required {
                // Intelephense reports its index as a flag, not as a progress token.
                let active = st.indexing
                    || st.progress_tokens.iter().any(|token| match self.language {
                        lang::Lang::Cpp => token == "backgroundIndexProgress",
                        lang::Lang::Dart => token == "ANALYZING",
                        lang::Lang::Swift => {
                            token.starts_with("indexing.")
                                || token.starts_with("package-reloading.")
                        }
                        _ => false,
                    });
                // sourcekit-lsp began its index 5 s after start here, and answers with a partial
                // list until then. ponytail: fixed waits; an index that begins later is not seen.
                let first = if self.language == lang::Lang::Swift {
                    15
                } else {
                    3
                };
                let settled = match st.index_ended {
                    Some(t) => t.elapsed() >= index_quiet(self.language),
                    None => {
                        index_searched(self.language, &st)
                            || self.spawned.elapsed() >= Duration::from_secs(first)
                    }
                };
                // After a change the index run must be seen to end; ponytail: 5 s if none starts.
                let pending = st
                    .index_expected
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(5));
                if !active && settled && !pending {
                    return Ok(());
                }
            }
            // ponytail: Python falls back to 5 s after start, bash-language-server to 3 s
            // after its own pass over the project, if the log line never comes
            let fallback = match self.language {
                lang::Lang::Python => Some(Duration::from_secs(5)),
                lang::Lang::Bash => Some(Duration::from_secs(3)),
                _ => None,
            };
            // basedpyright lists its files again after a new or deleted one (3 s at most).
            let listing = python
                && st
                    .index_expected
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
            if !self.index_required
                && !listing
                && (st.quiescent && st.health != "error"
                    || fallback.is_some_and(|f| self.spawned.elapsed() > f))
            {
                drop(st);
                if lock(&self.unread).1.is_empty() {
                    return Ok(());
                }
                // Then the status is looked at again: by now it says so if the project is reloaded.
                if !self.has_read_all(deadline) {
                    if !self.alive() {
                        return Err(Error::Stopped.to_string());
                    }
                    if deadline <= Instant::now() {
                        return Err(Error::Timeout.to_string());
                    }
                    let waited = lock(&self.unread).0.elapsed();
                    std::thread::sleep(
                        (waited / 4).clamp(Duration::from_millis(2), Duration::from_millis(50)),
                    );
                }
                continue;
            }
            if Instant::now() >= deadline {
                return Err(loading_message(self.language, &st, self.spawned.elapsed()));
            }
            drop(st);
            if !self.alive() {
                return Err(Error::Stopped.to_string());
            }
            std::thread::sleep(
                Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
    // ponytail: re-reads every open file (at most 64); compare size and mtime first if a profile shows it
    pub fn sync_open(&self) -> Result<Vec<PathBuf>, Error> {
        // `watched` before `docs`, never while holding it: `outside_changes` takes them in
        // this order, and the other way round two calls waited for each other for ever.
        let root = lock(&self.watched).0.clone();
        let mut docs = lock(&self.docs);
        let paths: Vec<_> = docs.keys().cloned().collect();
        let mut changed = Vec::new();
        for path in paths {
            // A regular file below the root, at most 8 MB (tools::project_text); one
            // that is gone was deleted by another program, and one that cannot be read
            // now (replaced by a link, grown past the limit, not UTF-8 any more) is
            // closed the same way, unread: the server's copy is stale, and an error here
            // would fail every later call of the session because of that one file.
            let read = if std::fs::symlink_metadata(&path)
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                None
            } else {
                Some(crate::tools::project_text(&root, &path))
            };
            match read {
                Some(Ok(text)) => {
                    if let Some((version, old, _, sent_at)) = docs.get_mut(&path)
                        && *old != text
                    {
                        *sent_at = Instant::now();
                        let next = version.saturating_add(1);
                        self.notify(
                            "textDocument/didChange",
                            obj(vec![
                                (
                                    "textDocument",
                                    obj(vec![("uri", s(&uri(&path))), ("version", number(next))]),
                                ),
                                ("contentChanges", array(vec![obj(vec![("text", s(&text))])])),
                            ]),
                        )?;
                        *version = next;
                        *old = text;
                        changed.push(path);
                    }
                }
                Some(Err(_)) | None => {
                    self.notify(
                        "textDocument/didClose",
                        obj(vec![("textDocument", obj(vec![("uri", s(&uri(&path)))]))]),
                    )?;
                    docs.remove(&path);
                    lock(&self.state).symbols_at.remove(&path);
                    self.definitions_changed(None, Instant::now());
                }
            }
        }
        drop(docs);
        if !changed.is_empty() {
            self.definitions_changed(None, Instant::now());
        }
        // Intelephense (1.14.4) re-reads a changed document's symbols only when asked for its
        // outline or when it diagnoses it: after the change above, a references request sent
        // at once was answered from the old symbols (measured: 0 after a `git checkout` had
        // restored the files). The outline is the cheap way (no diagnosis). With diagnostics
        // on type the re-read came 1 s after every change, as a side effect; on save, only
        // after one.
        self.take_symbols(Instant::now() + Duration::from_secs(5), None);
        Ok(changed)
    }
    pub fn references(
        &self,
        path: &Path,
        position: Value,
        deadline: Instant,
        include_declaration: bool,
    ) -> Result<Value, Error> {
        for attempt in 0..=3 {
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Err(Error::Timeout);
            }
            let result = self.request(
                "textDocument/references",
                obj(vec![
                    ("textDocument", obj(vec![("uri", s(&uri(path)))])),
                    ("position", position.clone()),
                    (
                        "context",
                        obj(vec![(
                            "includeDeclaration",
                            Value::Bool(include_declaration),
                        )]),
                    ),
                ]),
                timeout,
            );
            if matches!(result, Err(Error::Rpc(-32801, _))) && attempt < 3 {
                let pause = Duration::from_millis(200);
                if deadline.saturating_duration_since(Instant::now()) < pause {
                    return Err(Error::Timeout);
                }
                std::thread::sleep(pause);
            } else {
                return result;
            }
        }
        Err(Error::Timeout)
    }
    /// Until rust-analyzer has read the project's folders and watches them it answers `null` for
    /// every file (a file without symbols gets `[]`): that is asked for again until it is ready.
    pub fn symbols(&self, path: &Path, deadline: Instant) -> Result<Value, Error> {
        let ready = || self.language != lang::Lang::Rust || lock(&self.state).quiescent;
        let mut loading = false;
        loop {
            let ready_before = ready();
            let res = self.symbols_now(path, deadline);
            loading = match &res {
                Ok(Value::Null) => !(ready_before && ready()),
                Err(Error::Timeout) => loading,
                _ => false,
            };
            if !loading {
                return res;
            }
            let pause = Duration::from_millis(200);
            if deadline.saturating_duration_since(Instant::now()) < pause {
                let state = lock(&self.state);
                let elapsed = self.spawned.elapsed();
                return Err(Error::Loading(loading_message(
                    self.language,
                    &state,
                    elapsed,
                )));
            }
            std::thread::sleep(pause);
        }
    }
    /// For an outline that the answer can do without: `null` while the server loads.
    pub fn symbols_now(&self, path: &Path, deadline: Instant) -> Result<Value, Error> {
        for attempt in 0..=3 {
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Err(Error::Timeout);
            }
            // Intelephense answers from its parse tree, reading the symbols first when the
            // text changed since it last did (its `readyDocument(uri, 2)`): the time of the
            // request stands for that reading, and a reading after a change counts as one
            // (State::definitions).
            let asked_at = Instant::now();
            let sent_at = lock(&self.docs).get(path).map(|d| d.3);
            let stale = sent_at.is_some_and(|s| {
                lock(&self.state)
                    .symbols_at
                    .get(path)
                    .is_none_or(|t| *t < s)
            });
            let res = self.request(
                "textDocument/documentSymbol",
                obj(vec![("textDocument", obj(vec![("uri", s(&uri(path)))]))]),
                timeout,
            );
            if matches!(res, Err(Error::Rpc(-32801, _))) && attempt < 3 {
                let pause = Duration::from_millis(200);
                if deadline.saturating_duration_since(Instant::now()) < pause {
                    return Err(Error::Timeout);
                }
                std::thread::sleep(pause);
            } else {
                if res.is_ok() {
                    let mut st = lock(&self.state);
                    st.symbols_at.insert(path.to_path_buf(), asked_at);
                    if stale {
                        st.definitions += 1;
                    }
                }
                return res.map(|r| self.hierarchify(path, r));
            }
        }
        Err(Error::Timeout)
    }
    fn hierarchify(&self, path: &Path, result: Value) -> Value {
        let Value::Arr(items) = &result else {
            return result;
        };
        if items.is_empty()
            || items
                .iter()
                .any(|i| i.get("location").is_none() || i.get("selectionRange").is_some())
        {
            return result;
        }
        let text = lock(&self.docs)
            .get(path)
            .map(|d| d.1.clone())
            .unwrap_or_default();
        let encoding = lock(&self.encoding).clone();
        nest_flat(items, &text, &encoding)
            .map(Value::Arr)
            .unwrap_or(result)
    }
    pub fn status_text(&self) -> String {
        let stalled = self.out.stalled().as_secs();
        if stalled >= 5 {
            return format!("not reading its input for {stalled} s");
        }
        let st = lock(&self.state);
        if !st.message.is_empty() {
            st.message.clone()
        } else if !st.progress.is_empty() {
            st.progress.clone()
        } else if !st.health.is_empty() {
            st.health.clone()
        } else {
            "starting".into()
        }
    }
    pub fn stop(&self) -> Option<i32> {
        if let Some(index) = &self.index {
            index.stop();
        }
        let _ = self.request("shutdown", Value::Null, Duration::from_secs(2));
        let _ = self.notify("exit", Value::Null);
        let start = Instant::now();
        let mut child = lock(&self.child);
        while start.elapsed() < Duration::from_secs(1) {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        #[cfg(unix)]
        unsafe {
            kill(-(child.id() as i32), 9);
        }
        #[cfg(windows)]
        drop(lock(&self.job).take());
        let _ = child.kill();
        child.wait().ok().and_then(|s| s.code())
    }
}
#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}
impl Drop for Client {
    fn drop(&mut self) {
        if let Some(index) = &self.index {
            index.stop();
        }
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        unsafe {
            kill(-(child.id() as i32), 9);
        }
        #[cfg(windows)]
        drop(self.job.get_mut().unwrap_or_else(|e| e.into_inner()).take());
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(windows)]
pub struct Job(*mut std::ffi::c_void);
#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
#[repr(C)]
struct BasicLimits {
    per_process: i64,
    per_job: i64,
    flags: u32,
    min_working: usize,
    max_working: usize,
    active: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}
#[cfg(windows)]
#[repr(C)]
struct IoCounters {
    read_ops: u64,
    write_ops: u64,
    other_ops: u64,
    read_bytes: u64,
    write_bytes: u64,
    other_bytes: u64,
}
#[cfg(windows)]
#[repr(C)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: IoCounters,
    process_memory: usize,
    job_memory: usize,
    peak_process: usize,
    peak_job: usize,
}
#[cfg(windows)]
#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread: u32,
    process: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}
#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(
        attributes: *mut std::ffi::c_void,
        name: *const u16,
    ) -> *mut std::ffi::c_void;
    fn SetInformationJobObject(
        job: *mut std::ffi::c_void,
        class: i32,
        info: *const std::ffi::c_void,
        length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: *mut std::ffi::c_void, process: *mut std::ffi::c_void) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> *mut std::ffi::c_void;
    fn Thread32First(snapshot: *mut std::ffi::c_void, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: *mut std::ffi::c_void, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, thread: u32) -> *mut std::ffi::c_void;
    fn ResumeThread(thread: *mut std::ffi::c_void) -> u32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}
#[cfg(windows)]
impl Job {
    /// `most` is how many processes there can be in it at once: Windows refuses to start another.
    fn attach(child: &Child, home: &Path, most: Option<u32>) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if handle.is_null() {
                crate::daemon::log(home, "daemon.log", "server job creation failed");
                return None;
            }
            let mut limits: ExtendedLimits = std::mem::zeroed();
            limits.basic.flags = 0x2000;
            if let Some(most) = most {
                limits.basic.flags |= 0x8;
                limits.basic.active = most;
            }
            if SetInformationJobObject(
                handle,
                9,
                (&limits as *const ExtendedLimits).cast(),
                std::mem::size_of::<ExtendedLimits>() as u32,
            ) == 0
                || AssignProcessToJobObject(handle, child.as_raw_handle()) == 0
            {
                CloseHandle(handle);
                crate::daemon::log(home, "daemon.log", "server job assignment failed");
                return None;
            }
            Some(Self(handle))
        }
    }
}
/// Starts a program that can start no other: it is created suspended, put into a job that holds one
/// process, and only then runs. Without a console, because Windows starts a program for that too. A
/// shim that starts the real program ends here.
#[cfg(windows)]
pub fn spawn_alone(command: &mut Command, home: &Path) -> io::Result<(Child, Job)> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x8;
    const CREATE_SUSPENDED: u32 = 0x4;
    let mut child = command
        .creation_flags(DETACHED_PROCESS | CREATE_SUSPENDED)
        .spawn()?;
    let job = Job::attach(&child, home, Some(1))
        .ok_or_else(|| io::Error::other("no job object"))
        .and_then(|job| resume(child.id()).map(|()| job));
    match job {
        Ok(job) => Ok((child, job)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}
/// The standard library gives no handle to the first thread of a child, so it is looked up.
#[cfg(windows)]
fn resume(process: u32) -> io::Result<()> {
    const THREADS: u32 = 0x4;
    const SUSPEND_RESUME: u32 = 0x2;
    let mut resumed = false;
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(THREADS, 0);
        if snapshot as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut entry: ThreadEntry = std::mem::zeroed();
        entry.size = std::mem::size_of::<ThreadEntry>() as u32;
        let mut more = Thread32First(snapshot, &mut entry);
        while more != 0 {
            if entry.process == process {
                let thread = OpenThread(SUSPEND_RESUME, 0, entry.thread);
                if !thread.is_null() {
                    resumed |= ResumeThread(thread) != u32::MAX;
                    CloseHandle(thread);
                }
            }
            entry.size = std::mem::size_of::<ThreadEntry>() as u32;
            more = Thread32Next(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    resumed
        .then_some(())
        .ok_or_else(|| io::Error::other("its first thread did not start"))
}
#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn character(position: &Value) -> u64 {
        match position.get("character") {
            Some(Value::Num(n)) => *n as u64,
            other => panic!("character: {other:?}"),
        }
    }
    #[test]
    fn flat_symbols_nest_by_containment() {
        // What bash-language-server answers: a `location` per symbol, locals of a function
        // named as its `containerName`, and no selection range anywhere.
        let text = "export A='a'\nfunction f() {\n  local x=1\n}\n";
        let flat = crate::json::parse(
            r#"[
  {"name":"A","kind":13,"location":{"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":12}}}},
  {"name":"f","kind":12,"location":{"range":{"start":{"line":1,"character":0},"end":{"line":3,"character":1}}}},
  {"name":"x","kind":13,"location":{"range":{"start":{"line":2,"character":8},"end":{"line":2,"character":11}}},"containerName":"f"}
]"#,
        )
        .unwrap();
        let tree = nest_flat(flat.as_array().unwrap(), text, "utf-16").unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].str_at("name"), Some("A"));
        let selection = tree[0].get("selectionRange").unwrap();
        assert_eq!(character(selection.get("start").unwrap()), 7);
        assert_eq!(character(selection.get("end").unwrap()), 8);
        let f = &tree[1];
        assert_eq!(f.str_at("name"), Some("f"));
        let children = f.get("children").unwrap().as_array().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].str_at("name"), Some("x"));
        assert_eq!(
            character(
                children[0]
                    .get("selectionRange")
                    .unwrap()
                    .get("start")
                    .unwrap()
            ),
            8
        );
        // `function f() {` starts at the keyword; the name is still what gets selected.
        assert_eq!(
            character(f.get("selectionRange").unwrap().get("start").unwrap()),
            9
        );
    }
    #[test]
    fn intelephense_stores_under_the_home() {
        let home = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-tmp")
            .join(format!("intelephense-{}", std::process::id()));
        let command = lang::ServerCommand {
            program: PathBuf::from("node"),
            args: vec![],
            tsserver: None,
            env: vec![],
        };
        let options = initialization_options(
            lang::Lang::Php,
            Path::new("/projects/site"),
            &home,
            &command,
        );
        let storage = options.str_at("storagePath").unwrap();
        let global = options.str_at("globalStoragePath").unwrap();
        assert!(Path::new(storage).starts_with(&home));
        assert!(Path::new(global).starts_with(&home));
        assert_ne!(storage, global);
        assert!(Path::new(global).is_dir());
        for plain in [lang::Lang::Python, lang::Lang::Dart] {
            assert_eq!(
                initialization_options(plain, Path::new("/p"), &home, &command),
                Value::Null
            );
        }
        std::fs::remove_dir_all(&home).unwrap();
    }
    #[test]
    fn stamps_follow_the_files_of_the_language() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-tmp")
            .join(format!("stamps-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub/.hidden")).unwrap();
        std::fs::write(dir.join("a.php"), "<?php").unwrap();
        std::fs::write(dir.join("sub/b.php"), "<?php").unwrap();
        std::fs::write(dir.join("sub/c.dart"), "").unwrap();
        std::fs::write(dir.join("sub/.hidden/d.php"), "<?php").unwrap();
        let php = stamps([&dir], lang::Lang::Php);
        assert_eq!(php.len(), 2, "{php:?}");
        assert!(php.contains_key(&dir.join("sub/b.php")));
        assert_eq!(stamps([&dir], lang::Lang::Bash).len(), 0);
        // A change of content changes the stamp; a new file appears; a deleted one goes.
        std::fs::write(dir.join("sub/b.php"), "<?php echo 1;").unwrap();
        std::fs::write(dir.join("sub/e.php"), "<?php").unwrap();
        std::fs::remove_file(dir.join("a.php")).unwrap();
        let after = stamps([&dir], lang::Lang::Php);
        assert_ne!(after[&dir.join("sub/b.php")], php[&dir.join("sub/b.php")]);
        assert!(after.contains_key(&dir.join("sub/e.php")));
        assert!(!after.contains_key(&dir.join("a.php")));
        // A link is no file of the project, whatever it points to: it is not told of.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("sub/e.php"), dir.join("sub/link.php")).unwrap();
            std::os::unix::fs::symlink("/dev/zero", dir.join("sub/device.php")).unwrap();
            let with_links = stamps([&dir], lang::Lang::Php);
            assert!(!with_links.contains_key(&dir.join("sub/link.php")));
            assert!(!with_links.contains_key(&dir.join("sub/device.php")));
            assert_eq!(with_links.len(), after.len());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn the_servers_that_watch_nothing_are_told_of_changes() {
        for language in [
            lang::Lang::Swift,
            lang::Lang::Go,
            lang::Lang::Python,
            lang::Lang::Rust,
            lang::Lang::Php,
            lang::Lang::Bash,
        ] {
            assert!(watches(language), "{}", language.name());
        }
        // The Dart server watches the files itself (created, changed and deleted files
        // were seen without a notification, measured on 3.14); the other servers too.
        for language in [
            lang::Lang::Dart,
            lang::Lang::Kotlin,
            lang::Lang::TypeScript,
            lang::Lang::Vue,
            lang::Lang::Cpp,
        ] {
            assert!(!watches(language), "{}", language.name());
        }
    }
    #[test]
    fn intelephense_is_loaded_once_its_search_said_so() {
        assert!(index_quiet(lang::Lang::Php).is_zero());
        assert_eq!(index_quiet(lang::Lang::Dart), Duration::from_secs(1));
        let mut state = State::default();
        // No search logged yet: the fixed wait after start applies.
        assert!(!index_searched(lang::Lang::Php, &state));
        // The line is in, but the search it announces may still be running.
        state.index_searched_at = Some(Instant::now());
        assert!(!index_searched(lang::Lang::Php, &state));
        // Half a second later the run would have begun; none did, so there is none.
        state.index_searched_at = Some(Instant::now() - Duration::from_millis(600));
        assert!(index_searched(lang::Lang::Php, &state));
        // Only Intelephense says it this way, and a run that began is waited for instead.
        assert!(!index_searched(lang::Lang::Dart, &state));
        state.index_began = Some(Instant::now());
        assert!(!index_searched(lang::Lang::Php, &state));
    }
    #[test]
    fn kotlin_import_states() {
        let state = |text: &str| kotlin_import_state(&json::parse(text).unwrap());
        assert_eq!(state(r#"{"phase":"IMPORTING","folders":[]}"#), None);
        assert_eq!(
            state(
                r#"{"phase":"FINISHED","folders":[{"folderUri":"file:///a/","tool":"gradle","status":"SUCCESS"}]}"#
            ),
            Some(None)
        );
        assert_eq!(
            state(
                r#"{"phase":"FINISHED","folders":[{"folderUri":"file:///a/","tool":"gradle","status":"FAILED","message":"Gradle sync failed"}]}"#
            ),
            Some(Some("FAILED: Gradle sync failed".into()))
        );
        assert_eq!(
            state(
                r#"{"phase":"FINISHED","folders":[{"folderUri":"file:///a/","status":"BLOCKED","message":"noBuildSystemFound"}]}"#
            ),
            Some(Some("BLOCKED: noBuildSystemFound".into()))
        );
        let error = |text: &str| kotlin_import_error(&json::parse(text).unwrap());
        assert_eq!(
            error(
                r#"{"type":1,"message":"Found 1 JDK's, but none of them is compatible with Gradle: Gradle 7.6.2. \nPlease install a valid Java 19 distribution."}"#
            ),
            Some("FAILED: Found 1 JDK's, but none of them is compatible with Gradle: Gradle 7.6.2. Please install a valid Java 19 distribution.".into())
        );
        assert_eq!(
            error(r#"{"type":3,"message":"Gradle import started"}"#),
            None
        );
        assert_eq!(error(r#"{"type":1,"message":"Out of memory"}"#), None);
    }

    #[test]
    fn vue_relay_and_project() {
        let triples = relay_triples(
            &json::parse(r#"[[1,"_vue:projectInfo",{"file":"x"}],[2,"other",null]]"#).unwrap(),
        );
        assert_eq!(triples.len(), 2);
        assert_eq!(triples[0].1, "_vue:projectInfo");
        assert_eq!(
            relay_response(triples[0].0.clone(), Value::Null),
            json::parse("[[1,null]]").unwrap()
        );
        assert!(vue_project(r#"{"dependencies":{"vue":"3"}}"#));
        assert!(!vue_project(r#"{"dependencies":{"vue-router":"4"}}"#));
    }
    #[test]
    fn intelephense_clear_push_keeps_the_last_diagnosis() {
        let file = Path::new("/p/a.php");
        let mut st = State::default();
        let real = json::parse(
            r#"{"uri":"file:///p/a.php","version":3,"diagnostics":[{"message":"Undefined type 'Old'","severity":1}]}"#,
        )
        .unwrap();
        diagnostics_pushed(&mut st, file, &real);
        let items = st.diagnostics[file].clone();
        assert_eq!(items.len(), 1);
        assert_eq!(st.diagnostic_pushes[file], 1);
        assert_eq!(st.diagnostic_versions[file], 3);
        assert_eq!(st.diagnosed_with[file], st.definitions);
        assert!(st.symbols_at.contains_key(file));
        let pushed_at = st.diagnostic_push_at[file];
        // Its 50-document store dropping the file is published empty with isClear: not a
        // diagnosis, so the real one stays and counts as the one push.
        let clear =
            json::parse(r#"{"uri":"file:///p/a.php","diagnostics":[],"isClear":true}"#).unwrap();
        diagnostics_pushed(&mut st, file, &clear);
        assert_eq!(st.diagnostics[file], items);
        assert_eq!(st.diagnostic_pushes[file], 1);
        assert_eq!(st.diagnostic_push_at[file], pushed_at);
        // An empty set without the mark is a diagnosis: the file is clean now.
        let empty = json::parse(r#"{"uri":"file:///p/a.php","diagnostics":[]}"#).unwrap();
        diagnostics_pushed(&mut st, file, &empty);
        assert!(st.diagnostics[file].is_empty());
        assert_eq!(st.diagnostic_pushes[file], 2);
    }
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_device_has_no_text() {
        assert_eq!(server_text(Path::new("/dev/zero")), None);
    }
    #[test]
    fn folders_that_rust_analyzer_registers() {
        let params = json::parse(
            r#"{"registrations":[{"id":"w","method":"workspace/didChangeWatchedFiles","registerOptions":{"watchers":[
                {"globPattern":"/Users/me/acme/**/*.rs"},{"globPattern":"/Users/me/acme/**/*.md"},
                {"globPattern":"C:\\work\\acme/**/*.rs"},{"globPattern":"/Users/me/acme/Cargo.toml"}]}},
                {"id":"d","method":"textDocument/didSave"}]}"#,
        )
        .unwrap();
        assert_eq!(
            registered_folders(&params),
            [
                PathBuf::from("/Users/me/acme"),
                PathBuf::from(r"C:\work\acme")
            ]
        );
    }
    #[test]
    fn configuration_reply() {
        let params = json::parse(
            r#"{"items":[{"section":"gopls"},{"section":"other"},{"section":"python"}]}"#,
        )
        .unwrap();
        let reply = |python| {
            let method = "workspace/configuration";
            server_reply(method, Some(&params), Path::new("."), python)
        };
        let gopls = || obj(vec![("symbolScope", s("workspace"))]);
        assert_eq!(
            reply(None),
            Ok(array(vec![gopls(), Value::Null, Value::Null]))
        );
        let python = obj(vec![("pythonPath", s("/bin/tocapu"))]);
        assert_eq!(
            reply(Some(Path::new("/bin/tocapu"))),
            Ok(array(vec![gopls(), Value::Null, python]))
        );
    }
    #[test]
    fn a_new_go_file_can_be_a_new_package() {
        let time = std::time::SystemTime::UNIX_EPOCH;
        let stamps = |files: &[(&str, u64)]| -> Stamps {
            files
                .iter()
                .map(|(name, len)| (PathBuf::from(name), (time, *len)))
                .collect()
        };
        let before = stamps(&[("a/a.go", 5), ("b/b.go", 0)]);
        for (now, new) in [
            (stamps(&[("a/a.go", 9), ("b/b.go", 0)]), false),
            (stamps(&[("a/a.go", 5)]), false),
            (stamps(&[("a/a.go", 5), ("b/b.go", 7)]), true),
            (stamps(&[("a/a.go", 5), ("c/c.go", 7)]), true),
        ] {
            assert_eq!(new_go_package(&before, &now), new, "{now:?}");
        }
    }
    #[test]
    fn flycheck_progress() {
        let mut tokens = BTreeSet::new();
        let parse = |s| json::parse(s).unwrap();
        let mut state = Flycheck::NotRun;
        state = flycheck_transition(
            state,
            &parse(r#"{"token":"other","value":{"kind":"begin","title":"index"}}"#),
            &mut tokens,
        );
        assert_eq!(state, Flycheck::NotRun);
        state = flycheck_transition(
            state,
            &parse(r#"{"token":"a","value":{"kind":"begin","title":"cargo check workspace"}}"#),
            &mut tokens,
        );
        assert_eq!(state, Flycheck::Running);
        state = flycheck_transition(
            state,
            &parse(r#"{"token":"a","value":{"kind":"end"}}"#),
            &mut tokens,
        );
        assert_eq!(state, Flycheck::Finished);
        state = flycheck_transition(
            state,
            &parse(r#"{"token":"flycheck-1","value":{"kind":"begin"}}"#),
            &mut tokens,
        );
        assert_eq!(state, Flycheck::Running);
    }
    #[test]
    fn files_changed_by_others_are_found() {
        let root = std::env::temp_dir().join(format!("tocapu-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["sub", "vendor", ".git"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        for name in ["go.mod", "same.go", "sub/changed.go", "gone.go", "a.py"] {
            write(name, "1");
        }
        let go = lang::Lang::Go;
        let before = stamps([&root], go);
        assert_eq!(before.len(), 4);
        assert!(changed_paths(&before, &stamps([&root], go)).is_empty());
        write("sub/changed.go", "longer");
        write("sub/new.go", "1");
        write("vendor/new.go", "1");
        write(".git/new.go", "1");
        write("b.py", "1");
        std::fs::remove_file(root.join("gone.go")).unwrap();
        let mut found: Vec<_> = changed_files(&changed_paths(&before, &stamps([&root], go)))
            .iter()
            .map(|change| {
                let uri = change.str_at("uri").unwrap();
                let name = uri.rsplit('/').next().unwrap().to_string();
                (name, change.get("type").and_then(id_number).unwrap())
            })
            .collect();
        found.sort();
        let expected = [("changed.go", 2), ("gone.go", 3), ("new.go", 1)];
        assert_eq!(found, expected.map(|(name, kind)| (name.to_string(), kind)));
        assert_eq!(stamps([&root], lang::Lang::Python).len(), 2);
        assert!(stamps([&root], lang::Lang::Rust).is_empty());
        // Of a target folder only what the server asks for, and `src/target` is no such folder.
        for dir in ["target/out", "src/target", "marked/debug"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            write(&format!("{dir}/x.rs"), "1");
        }
        write("Cargo.toml", "1");
        write("marked/CACHEDIR.TAG", "1");
        let watched = |roots: &[PathBuf]| {
            let mut found: Vec<_> = stamps(roots, lang::Lang::Rust).into_keys().collect();
            found.sort();
            found
        };
        std::fs::create_dir_all(root.join("src/venv")).unwrap();
        write("src/venv/x.rs", "1");
        let (manifest, module) = (root.join("Cargo.toml"), root.join("src/target/x.rs"));
        let venv = root.join("src/venv/x.rs");
        assert_eq!(
            watched(std::slice::from_ref(&root)),
            [manifest.clone(), module.clone(), venv.clone()]
        );
        #[cfg(unix)]
        {
            // Two links that lead into each other, and one to a folder above.
            let link = |to: &str, from: &str| {
                std::os::unix::fs::symlink(root.join(to), root.join(from)).unwrap()
            };
            for dir in ["other/deep", "third", "linking/src"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            write("other/deep/x.rs", "1");
            write("linking/Cargo.toml", "1");
            link("other", "linking/src/other");
            link("third", "other/third");
            link("other", "third/other");
            link("", "other/up");
            link("third", "linking/bazel-out");
            link("other/deep", "linking/tests");
            link("", "linking/src/up");
            link("other", "linking/src/twice");
            let found = watched(&[root.join("linking")]);
            let names = [
                "Cargo.toml",
                "src/other/deep/x.rs",
                "src/twice/deep/x.rs",
                "tests/x.rs",
            ];
            assert_eq!(found, names.map(|name| root.join("linking").join(name)));
            for dir in ["other", "third", "linking"] {
                std::fs::remove_dir_all(root.join(dir)).unwrap();
            }
        }
        let out = root.join("target/out");
        assert_eq!(
            watched(&[root.clone(), out.clone(), root.join("src")]),
            [manifest.clone(), module, venv, out.join("x.rs")]
        );
        // A marker in a root itself hides nothing, also if the root is inside another one.
        let marked = root.join("marked");
        assert_eq!(
            watched(&[root.clone(), marked.clone()]).len(),
            watched(std::slice::from_ref(&root)).len() + 1
        );
        assert_eq!(watched(std::slice::from_ref(&marked)).len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn text_as_the_server_has_it() {
        for same in ["a\nb", "a\r\nb", "a\r\r\nb", "\u{feff}a\nb"] {
            assert_eq!(text_hash(same), text_hash("a\nb"), "{same:?}");
        }
        assert_ne!(text_hash("a\nb"), text_hash("a\nc"));
    }
    #[test]
    fn loading_text() {
        let mut state = State::default();
        assert_eq!(
            loading_message(lang::Lang::Rust, &state, Duration::from_secs(8)),
            "rust-analyzer is still loading (no status yet, 8 s so far); call again"
        );
        state.progress = "indexing".into();
        assert!(loading_message(lang::Lang::Rust, &state, Duration::ZERO).contains("indexing"));
        state.message = "loading crates".into();
        assert!(
            loading_message(lang::Lang::Rust, &state, Duration::ZERO).contains("loading crates")
        );
    }
    #[test]
    fn decode_uris() {
        assert!(decode_file_uri("https://example.com/a").is_none());
        let p = decode_file_uri("file:///x/%C3%A9%20a.rs").unwrap();
        assert!(p.to_string_lossy().contains("é a.rs"));
        #[cfg(windows)]
        for uri in [
            "file:///c:/x/y.rs",
            "file:///C:/x/y.rs",
            "file:///c%3A/x/y.rs",
        ] {
            assert_eq!(decode_file_uri(uri), Some(PathBuf::from(r"C:\x\y.rs")));
        }
        #[cfg(not(windows))]
        assert_eq!(
            decode_file_uri("file:///x/y.rs"),
            Some(PathBuf::from("/x/y.rs"))
        );
    }
    #[test]
    fn uri_encoding() {
        assert!(uri(Path::new("/tmp/é space.rs")).ends_with("/tmp/%C3%A9%20space.rs"));
    }
    /// A server's input that takes nothing until the test lets it.
    struct Gate(mpsc::Receiver<()>, Arc<Mutex<Vec<u8>>>);
    impl Write for Gate {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.recv().map_err(|_| io::ErrorKind::BrokenPipe)?;
            lock(&self.1).extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[cfg(windows)]
    #[test]
    fn a_program_started_alone_starts_no_other() {
        let dir = std::env::temp_dir().join(format!("tocapu-job-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for alone in [false, true] {
            let mut command = Command::new("cmd");
            command
                .args(["/d", "/q"])
                .current_dir(&dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (mut child, job) = if alone {
                let (child, job) = spawn_alone(&mut command, &dir).unwrap();
                (child, Some(job))
            } else {
                (command.spawn().unwrap(), None)
            };
            let line = format!(
                "echo x> itself-{alone}\r\ncmd /d /c \"echo x> other-{alone}\"\r\nexit\r\n"
            );
            let mut input = child.stdin.take().unwrap();
            input.write_all(line.as_bytes()).unwrap();
            drop(input);
            child.wait().unwrap();
            drop(job);
            assert!(dir.join(format!("itself-{alone}")).exists(), "{alone}");
            assert_eq!(dir.join(format!("other-{alone}")).exists(), !alone);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_server_that_does_not_read_holds_up_no_sender() {
        let (open, gate) = mpsc::channel();
        let written = Arc::new(Mutex::new(Vec::new()));
        let pending: Arc<Mutex<Pending>> = Arc::default();
        let dead = Arc::new(AtomicBool::new(false));
        let out = Outbox::new(Gate(gate, written.clone()), pending.clone(), dead.clone());
        assert_eq!(out.stalled(), Duration::ZERO);
        let big = "x".repeat(1_000_000);
        let (tx, done) = mpsc::channel();
        let sender = out.clone();
        std::thread::spawn(move || {
            for text in [big.as_str(), "second", "third"] {
                sender.send(&s(text)).unwrap();
            }
            tx.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(10))
            .expect("send waited for the server");
        until("the stall is not seen", || !out.stalled().is_zero());
        assert!(matches!(
            out.send(&s(&"x".repeat(QUEUE_LIMIT))),
            Err(Error::Other(_))
        ));

        // Once it reads again, everything arrives, whole and in order.
        for _ in 0..200 {
            open.send(()).unwrap();
        }
        until("the messages did not arrive", || {
            lock(&written).ends_with(b"\"third\"") && out.stalled().is_zero()
        });
        until("the queue is not counted down", || {
            out.waiting.load(Ordering::SeqCst) == 0
        });
        let bytes = lock(&written).clone();
        let mut input = bytes.as_slice();
        for length in [1_000_000, 6, 5] {
            let Ok(Some(Value::Str(text))) = read_message(&mut input) else {
                panic!("a message is broken");
            };
            assert_eq!(text.len(), length);
        }

        // Its input closes: calls in flight end, later ones are refused.
        let (tx, answer) = mpsc::channel();
        lock(&pending).insert(1, tx);
        drop(open);
        for _ in 0..200 {
            let _ = out.send(&s("late"));
        }
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(dead.load(Ordering::SeqCst));
        until("a dead server is shown as stuck", || {
            out.stalled().is_zero()
        });
        assert!(matches!(out.send(&s("later")), Err(Error::Stopped)));
    }
    #[test]
    fn framing() {
        let data = b"Content-Length: 2\r\n\r\n{}Content-Length: 4\r\n\r\nnull";
        struct Chunks<'a>(&'a [u8]);
        impl std::io::Read for Chunks<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = buf.len().min(3).min(self.0.len());
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut r = BufReader::new(Chunks(data));
        assert!(matches!(read_message(&mut r), Ok(Some(Value::Obj(_)))));
        assert!(matches!(read_message(&mut r), Ok(Some(Value::Null))));
    }
    /// A server for a test: answers `initialize`, keeps the rest to itself.
    #[cfg(unix)]
    fn fake_server(dir: &Path) -> lang::ServerCommand {
        let script = dir.join("server.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cr=$(printf '\r')
while IFS= read -r line; do
  line=${line%"$cr"}
  case "$line" in
    Content-Length:*) len=${line#Content-Length: } ;;
    "") break ;;
  esac
done
body=$(dd bs=1 count="$len" 2>/dev/null)
case "$body" in
  *'"initialize"'*)
    id=${body#*\"id\":}
    id=${id%%,*}
    reply="{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}"
    printf 'Content-Length: %d\r\n\r\n%s' "${#reply}" "$reply"
    ;;
esac
cat > /dev/null
"#,
        )
        .unwrap();
        lang::ServerCommand {
            program: PathBuf::from("/bin/sh"),
            args: vec![script.to_string_lossy().into_owned()],
            tsserver: None,
            env: vec![],
        }
    }
    /// `sync_open` (diagnostics) and `outside_changes` (references) of two sessions on one
    /// project, while files change: neither waits for the other for ever.
    #[cfg(unix)]
    #[test]
    fn two_sessions_do_not_block_each_other() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-tmp")
            .join(format!("two-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let client = Client::start(
            &root,
            &dir.join("home"),
            lang::Lang::Go,
            Instant::now() + Duration::from_secs(20),
            fake_server(&dir),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        for i in 0..20 {
            let file = root.join(format!("f{i}.go"));
            std::fs::write(&file, "package p\n").unwrap();
            client.open(&file, "package p\n").unwrap();
        }
        let (done, finished) = mpsc::channel();
        for session in 0..2 {
            let (client, done, file) = (client.clone(), done.clone(), root.join("f0.go"));
            std::thread::spawn(move || {
                for i in 0..300 {
                    if session == 0 {
                        client.sync_open().unwrap();
                    } else {
                        std::fs::write(&file, format!("package p\n{}", "\n".repeat(i))).unwrap();
                        client.outside_changes();
                    }
                }
                done.send(()).unwrap();
            });
        }
        for _ in 0..2 {
            finished
                .recv_timeout(Duration::from_secs(30))
                .expect("two calls wait for each other");
        }
        client.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// An open document that cannot be read any more is closed in the server like a
    /// deleted one, and the session goes on: a change to another document is still told.
    #[cfg(unix)]
    #[test]
    fn a_document_that_cannot_be_read_is_closed_and_the_session_goes_on() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-tmp")
            .join(format!("unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        let home = dir.join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let client = Client::start(
            &root,
            &home,
            lang::Lang::Rust,
            Instant::now() + Duration::from_secs(20),
            fake_server(&dir),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        let a = root.join("a.rs");
        let b = root.join("b.rs");
        std::fs::write(&a, "fn a() {}\n").unwrap();
        std::fs::write(&b, "fn b() {}\n").unwrap();
        assert!(client.open(&a, "fn a() {}\n").unwrap());
        assert!(client.open(&b, "fn b() {}\n").unwrap());
        assert_eq!(lock(&client.docs).len(), 2);
        // Replaced by a link: not read; closed, and the change to `b` still told.
        std::fs::remove_file(&a).unwrap();
        std::os::unix::fs::symlink(root.join("b.rs"), &a).unwrap();
        std::fs::write(&b, "fn b() { println!(\"x\"); }\n").unwrap();
        let changed = client.sync_open().unwrap();
        assert_eq!(changed, vec![b.clone()]);
        {
            let docs = lock(&client.docs);
            assert!(!docs.contains_key(&a), "{docs:?}");
            assert_eq!(docs[&b].1, "fn b() { println!(\"x\"); }\n");
        }
        assert!(!lock(&client.state).symbols_at.contains_key(&a));
        // Grown past the limit, and not UTF-8 any more: the same, every time.
        std::fs::remove_file(&a).unwrap();
        for (i, content) in [
            vec![b' '; crate::tools::READ_LIMIT as usize + 1],
            vec![0xff, 0xfe, b'\n'],
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&a, &content).unwrap();
            let text = String::from_utf8_lossy(&content).into_owned();
            assert!(client.open(&a, &text).unwrap());
            let next = format!("fn b() {{ println!(\"{i}\"); }}\n");
            std::fs::write(&b, &next).unwrap();
            let changed = client.sync_open().unwrap();
            assert_eq!(changed, vec![b.clone()]);
            assert_eq!(lock(&client.docs)[&b].1, next);
            assert!(!lock(&client.docs).contains_key(&a));
        }
        // Deleted: closed, as before.
        std::fs::remove_file(&b).unwrap();
        assert_eq!(client.sync_open().unwrap(), Vec::<PathBuf>::new());
        assert!(lock(&client.docs).is_empty());
        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

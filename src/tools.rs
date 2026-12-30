use crate::{
    json::Value,
    lang::Lang,
    lsp::{Client, Error, State},
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
/// The path as the file system resolves it (through links, `.` and `..`), on Windows without
/// the `\\?\` of a verbatim path and of `\\?\UNC\`, which `Path::starts_with` would not take
/// for the plain form of the same path.
pub(crate) fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    let p = path.canonicalize()?;
    #[cfg(windows)]
    let p = PathBuf::from(windows_text(&p.to_string_lossy()));
    Ok(p)
}
/// Whether `file` is `root` or below it, both canonicalized: by whole components, so that
/// `D:\ab` is not below `D:\a`, a file of another drive is not below the root, and a root
/// that ends in a separator (a drive root, `D:\`) is the root of what lies below it.
pub(crate) fn contains(root: &Path, file: &Path) -> bool {
    #[cfg(windows)]
    {
        windows_contains(&root.to_string_lossy(), &file.to_string_lossy())
    }
    #[cfg(not(windows))]
    file.starts_with(root)
}
/// A Windows path as text for comparing one with another: `\` and `/` alike, the `\\?\` of
/// a verbatim path and the `\\?\UNC\` of a verbatim network path taken off (as `canonical`
/// takes them off), so that `\\?\D:\a`, `D:\a` and `d:/a` are the same path. The case stays.
#[cfg(any(windows, test))]
fn windows_text(path: &str) -> String {
    let text = path.replace('/', "\\");
    if text
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        return format!(r"\\{}", &text[8..]);
    }
    if text
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\"))
    {
        return text[4..].to_owned();
    }
    text
}
/// The components of an absolute Windows path as text, compared without regard to case (the
/// file system's rule): `D:\a\b` is `["d:", "a", "b"]`, the drive root `D:\` is `["d:"]`,
/// and the share of a network path is one component, `\\server\share\a` is
/// `["\\server\\share", "a"]`; `\a`, without a drive, is `["\\", "a"]`. `None` for a path that is not absolute and resolved (a
/// relative one, `D:` alone, a `.` or `..` in it), which is not compared.
#[cfg(any(windows, test))]
fn windows_parts(path: &str) -> Option<Vec<String>> {
    let text = windows_text(path).to_lowercase();
    if text.starts_with(r"\\.\") {
        return None;
    }
    let (root, rest) = if let Some(after) = text.strip_prefix(r"\\") {
        let mut names = after.splitn(3, '\\');
        let server = names.next()?;
        let share = names.next()?;
        if server.is_empty() || share.is_empty() {
            return None;
        }
        (
            format!(r"\\{server}\{share}"),
            names.next().unwrap_or("").to_owned(),
        )
    } else if let Some(rest) = text.strip_prefix('\\') {
        // Below the root of the current drive, whichever it is: a root of its own.
        ("\\".to_owned(), rest.to_owned())
    } else {
        let (drive, rest) = text.split_once(':')?;
        if drive.len() != 1 || !drive.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return None;
        }
        (format!("{drive}:"), rest.strip_prefix('\\')?.to_owned())
    };
    let mut parts = vec![root];
    for part in rest.split('\\') {
        match part {
            "" => {}
            "." | ".." => return None,
            other => parts.push(other.to_owned()),
        }
    }
    Some(parts)
}
/// `file` is `root` or below it, both as Windows paths are written (verbatim or plain).
#[cfg(any(windows, test))]
fn windows_contains(root: &str, file: &str) -> bool {
    let (Some(root), Some(file)) = (windows_parts(root), windows_parts(file)) else {
        return false;
    };
    root.len() <= file.len() && root.iter().zip(&file).all(|(a, b)| a == b)
}
fn relative(root: &Path, file: &Path) -> String {
    #[cfg(windows)]
    {
        let r = windows_text(&root.to_string_lossy());
        let f = windows_text(&file.to_string_lossy());
        f.get(r.len()..)
            .unwrap_or("")
            .trim_start_matches(['\\', '/'])
            .replace('\\', "/")
    }
    #[cfg(not(windows))]
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}
pub(crate) fn inside_root(root: &Path, file: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let normalize = |p: &Path| windows_text(&p.to_string_lossy());
        let root = normalize(root);
        let file = normalize(file);
        let r: Vec<_> = root.split('\\').filter(|s| !s.is_empty()).collect();
        let f: Vec<_> = file.split('\\').filter(|s| !s.is_empty()).collect();
        if r.len() > f.len() || !r.iter().zip(&f).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
            return None;
        }
        if f.contains(&"..") {
            return None;
        }
        Some(
            f.iter()
                .skip(r.len())
                .copied()
                .collect::<Vec<_>>()
                .join("/"),
        )
    }
    #[cfg(not(windows))]
    {
        if file
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return None;
        }
        Some(
            file.strip_prefix(root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/"),
        )
    }
}
/// The most that is read of a file of the project for tocapu's own purposes (a scan for a
/// name, a change to tell a server, a project file): a source file is far below it, a
/// data file of several GB named like one is not.
pub(crate) const READ_LIMIT: u64 = 8_000_000;
/// The text of a file of the project that tocapu reads for itself: a regular file (no
/// link, which can lead out of the project or to a device that never ends), below `root`
/// once both are canonicalized, at most `READ_LIMIT` bytes, UTF-8. `Err` says what rule
/// it breaks; nothing is read then.
pub(crate) fn project_text(root: &Path, path: &Path) -> Result<String, String> {
    use std::io::Read;
    let refuse = |what: String| format!("{} {what}; nothing was read", path.display());
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| refuse(format!("cannot be read ({e})")))?;
    if !meta.file_type().is_file() {
        return Err(refuse("is not a regular file".to_owned()));
    }
    if meta.len() > READ_LIMIT {
        return Err(refuse("is larger than 8 MB".to_owned()));
    }
    let file = canonical(path).map_err(|e| refuse(format!("cannot be found ({e})")))?;
    let root = canonical(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if !contains(&root, &file) {
        return Err(refuse(format!(
            "is outside the project root {}",
            root.display()
        )));
    }
    // `take`: a file that grew since `symlink_metadata` is cut off, and refused below.
    let mut text = String::new();
    std::fs::File::open(&file)
        .map_err(|e| refuse(format!("cannot be read ({e})")))?
        .take(READ_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|e| refuse(format!("cannot be read ({e})")))?;
    if text.len() as u64 > READ_LIMIT {
        return Err(refuse("is larger than 8 MB".to_owned()));
    }
    Ok(text)
}
pub fn session_root(project: Option<PathBuf>) -> Result<PathBuf, String> {
    let path = project
        .or_else(|| std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok())
        .ok_or("Please specify --project")?;
    let root = canonical(&path)
        .map_err(|_| "Please specify --project: project directory does not exist".to_string())?;
    #[allow(deprecated)]
    let home = std::env::home_dir().and_then(|p| canonical(&p).ok());
    if !root.is_dir()
        || root.parent().is_none()
        || home.is_some_and(|h| contains(&h, &root) && contains(&root, &h))
    {
        return Err("Please specify --project: choose a project directory".into());
    }
    Ok(root)
}
pub fn checked_path(root: &Path, raw: &str) -> Result<PathBuf, String> {
    let file = checked_entry(root, raw)?;
    if !file.is_file() {
        return Err(format!(
            "{raw} is outside the project root {}; nothing was read",
            root.display()
        ));
    }
    Ok(file)
}
fn checked_entry(root: &Path, raw: &str) -> Result<PathBuf, String> {
    let normalized = raw.replace(['\\', '/'], std::path::MAIN_SEPARATOR_STR);
    let path = Path::new(&normalized);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let file = canonical(&joined).map_err(|_| {
        format!(
            "{raw} is outside the project root {}; nothing was read",
            root.display()
        )
    })?;
    if !contains(root, &file) || !(file.is_file() || file.is_dir()) {
        return Err(format!(
            "{raw} is outside the project root {}; nothing was read",
            root.display()
        ));
    }
    Ok(file)
}
pub fn server_root(file: &Path, session: &Path, language: Lang) -> (PathBuf, bool) {
    if language == Lang::Swift && cfg!(target_os = "macos") {
        // An Xcode project or loose files is a project too: tocapu indexes it (src/swift.rs).
        return (crate::swift::root(file, session), false);
    }
    let mut dir = if file.is_dir() {
        file
    } else {
        file.parent().unwrap_or(session)
    };
    let mut nearest = None;
    let mut workspace = None;
    // Python: the outermost folder with any project file at all.
    let mut widest: Option<PathBuf> = None;
    let git_above = dir
        .ancestors()
        .take_while(|p| p.starts_with(session))
        .find(|p| p.join(".git").exists())
        .map(Path::to_path_buf);
    let stop = git_above.as_deref().unwrap_or(session);
    loop {
        let markers = language.markers();
        if language == Lang::Python && crate::python::has_requirements(dir) {
            widest = Some(dir.to_path_buf());
        }
        if markers.iter().any(|m| dir.join(m).is_file())
            || language == Lang::Python && crate::python::own_project(dir)
        {
            if nearest.is_none() {
                nearest = Some(dir.to_path_buf());
            }
            let outer = match language {
                Lang::Rust => std::fs::read_to_string(dir.join("Cargo.toml"))
                    .is_ok_and(|s| s.lines().any(|l| l.trim().starts_with("[workspace"))),
                Lang::Go => dir.join("go.work").is_file(),
                Lang::Kotlin => {
                    dir.join("settings.gradle").is_file()
                        || dir.join("settings.gradle.kts").is_file()
                }
                _ => true,
            };
            if outer {
                workspace = Some(dir.to_path_buf());
            }
        }
        if dir == stop {
            break;
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => break,
        }
    }
    let mut found = workspace.or(nearest);
    // pyproject.toml and pyrightconfig.json bound a Python root, setup.py and requirements.txt
    // only with an environment or a `src/` of their own: a tool folder inside
    // a repository that has setup.py or requirements.txt is imported as a package from the
    // repository root (`tools.audio`), and a server started in it would never see
    // the tests beside it. With neither, the git root (the `stop` directory) is the root.
    // It is too where the folder found is only one of those with such a file and the code
    // around it imports it by its path from there (`lib.core`): a file says what a folder
    // may be, an import what it is.
    if let (Some(inner), Some(widest)) = (&found, &widest)
        && inner.starts_with(widest)
        && inner != dir
        && crate::python::imported_from(dir, inner)
    {
        found = Some(dir.to_path_buf());
    }
    // A language without project files (shell scripts) has its root there too; nothing is
    // missing then.
    let missing = found.is_none() && !language.markers().is_empty();
    (found.unwrap_or_else(|| dir.to_path_buf()), missing)
}

fn starting_message(language: Lang, elapsed: Duration) -> String {
    format!(
        "{} is starting ({} s); call again",
        language.display(),
        elapsed.as_secs()
    )
}
type ServerKey = (PathBuf, Lang);
/// What a rename is to write, and what its answer says beyond the edit itself.
struct Renamed {
    files: Vec<RenameFile>,
    notes: Vec<String>,
    /// PHP: the file of a class-like whose stem is the old name, renamed with it (§3.7
    /// step 8).
    moved: Option<FileMove>,
    /// PHP: the kind of a renamed method, property or constant (`kind`'s name), whose
    /// uses the scan for the old name looks for.
    member: Option<String>,
    /// The selection range of the renamed name in the declaring file, before the rename.
    selection: Option<crate::edit::Range>,
}
/// The file of a renamed class-like, which carried the old name: renamed with it.
struct FileMove {
    from: PathBuf,
    to: PathBuf,
    from_rel: String,
    to_rel: String,
}
/// What the log says of a server that is given up.
fn lost_event(client: &Client) -> &'static str {
    if client.stuck() {
        "stuck (does not read its input)"
    } else {
        "crashed"
    }
}
fn semantic(language: Lang) -> Lang {
    if language == Lang::Vue {
        Lang::TypeScript
    } else {
        language
    }
}
fn clangd_notice(language: Lang, root: &Path) -> Option<&'static str> {
    (language == Lang::Cpp
        && ![
            "compile_commands.json",
            "build/compile_commands.json",
            "compile_flags.txt",
        ]
        .iter()
        .any(|p| root.join(p).is_file()))
    .then_some("clangd: no compile_commands.json; only open files are searched")
}
/// bash-language-server follows `source` only with a plain path; the files it said it could
/// not follow are named, since the files they source are not linked to this search.
fn bash_gaps(language: Lang, client: &Client, root: &Path) -> Option<String> {
    if language != Lang::Bash {
        return None;
    }
    let mut gaps: Vec<String> = lock(&client.state)
        .source_gaps
        .iter()
        .map(|p| relative(root, p))
        .collect();
    if gaps.is_empty() {
        return None;
    }
    gaps.sort();
    let more = gaps.len().saturating_sub(3);
    let shown = gaps.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    Some(format!(
        "bash-language-server does not follow a `source` with a computed path ({shown}{more}), so uses in what they source are missing here"
    ))
}
struct ServerEntry {
    client: Option<Arc<Client>>,
    starting: Option<Arc<Starting>>,
    last_call: Instant,
    failures: Vec<Instant>,
}
struct Starting {
    at: Instant,
    error: Mutex<Option<Error>>,
    /// Set when the start is no longer wanted: it ends the Swift index build it may be in.
    cancel: Arc<AtomicBool>,
}
#[derive(Debug, PartialEq, Eq)]
enum Recovery {
    Start,
    Wait(u64),
    Broken,
}
fn recovery(failures: &[Instant], now: Instant) -> Recovery {
    let Some(&last) = failures.last() else {
        return Recovery::Start;
    };
    let broken = failures
        .windows(3)
        .any(|window| window[2].saturating_duration_since(window[0]) <= Duration::from_secs(300));
    let elapsed = now.saturating_duration_since(last);
    if broken {
        return if elapsed >= Duration::from_secs(600) {
            Recovery::Start
        } else {
            Recovery::Broken
        };
    }
    let delay = [1, 5, 25][failures.len().saturating_sub(1).min(2)];
    let remaining = Duration::from_secs(delay).saturating_sub(elapsed);
    if remaining.is_zero() {
        Recovery::Start
    } else {
        Recovery::Wait(remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0))
    }
}
/// The edits that run now, each by the path it may write: its file, or the project for a rename.
/// Two edits wait for each other only if one path contains the other, so that a server that does
/// not answer holds up its own file and no other project.
#[derive(Default)]
struct WriteLocks {
    /// Who holds a lock or waits for one, in the order of arrival, and the last number given out.
    /// The first of those that exclude each other holds it, so that new edits of single files cannot
    /// keep a rename of the project waiting.
    queue: Mutex<(Vec<(u64, PathBuf)>, u64)>,
    freed: std::sync::Condvar,
}
struct WriteGuard<'a> {
    locks: &'a WriteLocks,
    number: u64,
}
impl WriteLocks {
    fn acquire(&self, path: &Path, deadline: Instant) -> Result<WriteGuard<'_>, String> {
        let mut queue = lock(&self.queue);
        queue.1 += 1;
        let number = queue.1;
        queue.0.push((number, path.to_path_buf()));
        // From here on dropping it takes the place in the queue back.
        let guard = WriteGuard {
            locks: self,
            number,
        };
        while queue
            .0
            .iter()
            .take_while(|(other, _)| *other != number)
            .any(|(_, other)| contains(other, path) || contains(path, other))
        {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                drop(queue);
                return Err(format!(
                    "another edit in {} is still running; nothing was changed; call again",
                    path.display()
                ));
            }
            queue = self
                .freed
                .wait_timeout(queue, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        Ok(guard)
    }
}
impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        lock(&self.locks.queue)
            .0
            .retain(|(number, _)| *number != self.number);
        self.locks.freed.notify_all();
    }
}
pub struct Shared {
    home: PathBuf,
    servers: Mutex<HashMap<ServerKey, ServerEntry>>,
    writes: WriteLocks,
    managed: bool,
    stopping: AtomicBool,
    starts: Mutex<Vec<std::thread::JoinHandle<()>>>,
}
impl Shared {
    pub fn new(home: PathBuf) -> Self {
        Self::make(home, false)
    }
    pub fn daemon(home: PathBuf) -> Self {
        Self::make(home, true)
    }
    fn make(home: PathBuf, managed: bool) -> Self {
        Self {
            home,
            servers: Mutex::new(HashMap::new()),
            writes: WriteLocks::default(),
            managed,
            stopping: AtomicBool::new(false),
            starts: Mutex::new(Vec::new()),
        }
    }
    fn event(&self, event: &str, key: &ServerKey) {
        if self.managed {
            crate::daemon::log(
                &self.home,
                "daemon.log",
                &format!("{event} {} {}", key.1.display(), key.0.display()),
            );
        }
    }
    /// Ends the swiftc runs of the Swift indexes, and with them the calls that wait for one:
    /// a first index takes longer than a stop should.
    pub fn stop_indexing(&self) {
        for (key, entry) in lock(&self.servers).iter() {
            if key.1 != Lang::Swift {
                continue;
            }
            if let Some(start) = &entry.starting {
                start.cancel.store(true, Ordering::SeqCst);
            }
            if let Some(client) = &entry.client {
                client.stop_indexing();
            }
        }
    }
    pub fn stop(&self) {
        let mut map = lock(&self.servers);
        self.stopping.store(true, Ordering::SeqCst);
        for entry in map.values() {
            if let Some(start) = &entry.starting {
                start.cancel.store(true, Ordering::SeqCst);
            }
        }
        let entries: Vec<_> = map.drain().map(|(_, entry)| entry).collect();
        drop(map);
        for entry in entries {
            if let Some(client) = entry.client {
                client.stop();
            }
        }
        for start in lock(&self.starts).drain(..) {
            let _ = start.join();
        }
    }
    pub fn restart(&self) {
        self.stop();
        self.stopping.store(false, Ordering::SeqCst);
        crate::daemon::log(&self.home, "daemon.log", "restart");
    }
    /// Stops one server so that the next call starts it again; not a failure. Only
    /// bash-language-server needs it (Client::outside_changes).
    fn restart_one(&self, key: &ServerKey) {
        let client = lock(&self.servers)
            .get_mut(key)
            .and_then(|entry| entry.client.take());
        if let Some(client) = client {
            self.event("restarted", key);
            client.stop();
        }
    }
    pub fn housekeep(&self, idle: Duration, all: bool) {
        let mut map = lock(&self.servers);
        let now = Instant::now();
        let mut stopped = Vec::new();
        for (key, e) in map.iter_mut() {
            if let Some(c) = &e.client {
                if !c.alive() {
                    let event = lost_event(c);
                    e.client.take();
                    e.failures.push(now);
                    self.event(event, key);
                    if matches!(recovery(&e.failures, now), Recovery::Broken) {
                        self.event("broken", key);
                    }
                } else if Arc::strong_count(c) == 1
                    && (all || now.duration_since(e.last_call) >= idle)
                {
                    stopped.push(e.client.take().unwrap());
                    self.event("stopped idle", key);
                }
            }
        }
        for e in map.values() {
            if let Some(start) = &e.starting
                && (all || now.duration_since(e.last_call) >= idle)
            {
                start.cancel.store(true, Ordering::SeqCst);
            }
        }
        map.retain(|_, e| {
            !(e.starting.is_some() && (all || now.duration_since(e.last_call) >= idle))
        });
        drop(map);
        for client in stopped {
            client.stop();
        }
    }
    pub fn has_servers(&self) -> bool {
        lock(&self.servers)
            .values()
            .any(|e| e.client.is_some() || e.starting.is_some())
    }
    pub fn status_text(&self) -> String {
        lock(&self.servers)
            .iter()
            .map(|((root, lang), e)| {
                format!(
                    "{} {} {} last-call={}s failures={}",
                    lang.display(),
                    root.display(),
                    e.client
                        .as_ref()
                        .map_or("stopped".to_string(), |c| c.status_text()),
                    e.last_call.elapsed().as_secs(),
                    e.failures.len()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
pub struct Tools {
    root: Result<PathBuf, String>,
    seen: Mutex<SeenSet>,
    shared: Arc<Shared>,
}
impl Tools {
    pub fn new(project: Option<PathBuf>, home: PathBuf) -> Self {
        Self::for_session(session_root(project), Arc::new(Shared::new(home)))
    }
    pub fn for_session(root: Result<PathBuf, String>, shared: Arc<Shared>) -> Self {
        Self {
            root,
            seen: Mutex::new(SeenSet::default()),
            shared,
        }
    }
    /// The server for a request that spans files (find_symbol over the project,
    /// references, rename): started, told of the files another program created, changed
    /// or deleted since the last call (`Client::wait_loaded`), and loaded (§1.5, §3.5).
    fn cross_file_client(
        &self,
        root: &Path,
        language: Lang,
        deadline: Instant,
    ) -> Result<Arc<Client>, String> {
        let mut client = self
            .client(root, language, deadline)
            .map_err(|e| e.to_string())?;
        client.wait_loaded(deadline)?;
        if client.restart_pending.load(Ordering::SeqCst) {
            // bash-language-server keeps a deleted file in its answers; a new start takes
            // a few hundred milliseconds.
            self.shared.restart_one(&(root.to_path_buf(), language));
            client = self
                .client(root, language, deadline)
                .map_err(|e| e.to_string())?;
            client.wait_loaded(deadline)?;
        }
        client.refresh_index(deadline)?;
        Ok(client)
    }
    fn client(&self, root: &Path, language: Lang, deadline: Instant) -> Result<Arc<Client>, Error> {
        let key = (root.to_path_buf(), language);
        let mut waiting: Option<Arc<Starting>> = None;
        // Read before the servers are locked: a look at a large project must not hold up the
        // calls of other languages. A start looks for itself (`lang::locate`).
        let plugin = (language == Lang::Dart)
            .then(|| crate::dart::refusal_again(root, &self.shared.home))
            .flatten();
        loop {
            let now = Instant::now();
            if let Some(start) = &waiting
                && let Some(error) = lock(&start.error).clone()
            {
                return Err(error);
            }
            if self.shared.stopping.load(Ordering::SeqCst) {
                return Err(Error::Stopped);
            }
            let mut map = loop {
                match self.shared.servers.try_lock() {
                    Ok(map) => break map,
                    Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(Error::Other(
                                "too many language servers are busy; call again".into(),
                            ));
                        }
                        std::thread::sleep(
                            Duration::from_millis(20).min(deadline.saturating_duration_since(now)),
                        );
                    }
                }
            };
            if let Some(start) = &waiting
                && let Some(error) = lock(&start.error).clone()
            {
                return Err(error);
            }
            if let Some(e) = map.get_mut(&key) {
                if let Some(start) = &e.starting {
                    let start = start.clone();
                    waiting = Some(start.clone());
                    drop(map);
                    if now >= deadline {
                        return Err(Error::Other(starting_message(language, start.at.elapsed())));
                    }
                    std::thread::sleep(
                        Duration::from_millis(20).min(deadline.saturating_duration_since(now)),
                    );
                    continue;
                }
                // The project may name a plugin since the start: the server is stopped then.
                if let Some(why) = &plugin
                    && e.client.is_some()
                {
                    let client = e.client.take();
                    drop(map);
                    if let Some(client) = client {
                        self.shared.event("stopped (a plugin is named)", &key);
                        client.stop();
                    }
                    return Err(Error::Other(why.clone()));
                }
                if let Some(c) = &e.client {
                    if c.alive() {
                        e.last_call = now;
                        return Ok(c.clone());
                    }
                    let event = lost_event(c);
                    e.client.take();
                    e.failures.push(now);
                    self.shared.event(event, &key);
                    if matches!(recovery(&e.failures, now), Recovery::Broken) {
                        self.shared.event("broken", &key);
                    }
                }
                if self.shared.managed {
                    match recovery(&e.failures, now) {
                        Recovery::Wait(n) => {
                            return Err(Error::Other(format!(
                                "language server restarting; wait {n} seconds; call again"
                            )));
                        }
                        Recovery::Broken => {
                            let mut hash = 0xcbf29ce484222325u64;
                            for b in root.to_string_lossy().bytes() {
                                hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                            }
                            let log = std::fs::read_to_string(
                                self.shared
                                    .home
                                    .join("logs")
                                    .join(format!("{}-{hash:016x}.log", language.name())),
                            )
                            .unwrap_or_default();
                            let lines: Vec<_> = log.lines().rev().take(10).collect();
                            return Err(Error::Other(format!(
                                "language server is broken; run `tocapu doctor`\n{}",
                                lines.into_iter().rev().collect::<Vec<_>>().join("\n")
                            )));
                        }
                        Recovery::Start => (),
                    }
                }
            }
            if self.shared.managed
                && map
                    .values()
                    .filter(|e| e.client.is_some() || e.starting.is_some())
                    .count()
                    >= 6
            {
                let victim = map
                    .iter()
                    .filter(|(_, e)| e.client.as_ref().is_some_and(|c| Arc::strong_count(c) == 1))
                    .min_by_key(|(_, e)| e.last_call)
                    .map(|(k, _)| k.clone());
                if let Some(victim) = victim {
                    let c = map.get_mut(&victim).unwrap().client.take().unwrap();
                    self.shared.event("evicted", &victim);
                    drop(map);
                    c.stop();
                    continue;
                }
                drop(map);
                if now >= deadline {
                    return Err(Error::Other(
                        "too many language servers are busy; call again".into(),
                    ));
                }
                std::thread::sleep(
                    Duration::from_millis(20).min(deadline.saturating_duration_since(now)),
                );
                continue;
            }
            let start = Arc::new(Starting {
                at: Instant::now(),
                error: Mutex::new(None),
                cancel: Arc::new(AtomicBool::new(false)),
            });
            let e = map.entry(key.clone()).or_insert_with(|| ServerEntry {
                client: None,
                starting: None,
                last_call: start.at,
                failures: Vec::new(),
            });
            e.starting = Some(start.clone());
            e.last_call = start.at;
            waiting = Some(start.clone());
            let shared = self.shared.clone();
            let thread_key = key.clone();
            let session = self.root.clone().unwrap_or_else(|_| root.to_path_buf());
            let handle = std::thread::spawn(move || {
                let limit = if language == Lang::Kotlin { 180 } else { 60 };
                let result = crate::lang::locate(language, &thread_key.0, &session, &shared.home)
                    .map_err(Error::Other)
                    .and_then(|command| {
                        // Swift without a project file the server reads gets tocapu's own
                        // index first; the call waits with "is starting" meanwhile. A build
                        // server of the project is started only with the user's word.
                        let index = if language == Lang::Swift {
                            crate::swift::Index::start(
                                &thread_key.0,
                                &shared.home,
                                start.cancel.clone(),
                            )
                            .map_err(Error::Other)?
                        } else {
                            None
                        };
                        if start.cancel.load(Ordering::SeqCst) {
                            return Err(Error::Stopped);
                        }
                        let client = Client::start(
                            &thread_key.0,
                            &shared.home,
                            language,
                            Instant::now() + Duration::from_secs(limit),
                            command,
                            index,
                            &shared.stopping,
                        )?;
                        // The units of the build just made are imported in the background;
                        // the first answers are partial until that is done.
                        client.settle_new_units(Instant::now() + Duration::from_secs(20));
                        Ok(client)
                    });
                if language == Lang::Vue
                    && let Ok(client) = &result
                {
                    let weak = Arc::downgrade(&shared);
                    let root = thread_key.0.clone();
                    client.set_relay(Arc::new(move |command, args| {
                        let shared = weak.upgrade()?;
                        let tools = Tools::for_session(Ok(root.clone()), shared);
                        let deadline = Instant::now() + Duration::from_secs(30);
                        let client = tools.client(&root, Lang::TypeScript, deadline).ok()?;
                        client
                            .request(
                                "workspace/executeCommand",
                                crate::lsp::obj(vec![
                                    ("command", crate::lsp::s("typescript.tsserverRequest")),
                                    (
                                        "arguments",
                                        Value::Arr(vec![crate::lsp::s(command), args.clone()]),
                                    ),
                                ]),
                                deadline.saturating_duration_since(Instant::now()),
                            )
                            .ok()?
                            .get("body")
                            .cloned()
                    }));
                }
                let mut map = lock(&shared.servers);
                let Some(entry) = map
                    .get_mut(&thread_key)
                    .filter(|e| e.starting.as_ref().is_some_and(|s| Arc::ptr_eq(s, &start)))
                else {
                    drop(map);
                    if let Ok(client) = result {
                        client.stop();
                    }
                    return;
                };
                entry.starting = None;
                match result {
                    Ok(client) => {
                        entry.client = Some(client);
                        entry.last_call = Instant::now();
                        shared.event("server started", &thread_key);
                    }
                    Err(error) => {
                        if shared.managed
                            && matches!(error, Error::Stopped)
                            && !start.cancel.load(Ordering::SeqCst)
                        {
                            entry.failures.push(Instant::now());
                            shared.event("crashed", &thread_key);
                            if matches!(recovery(&entry.failures, Instant::now()), Recovery::Broken)
                            {
                                shared.event("broken", &thread_key);
                            }
                        }
                        *lock(&start.error) = Some(error);
                    }
                }
            });
            let mut starts = lock(&self.shared.starts);
            starts.retain(|thread| !thread.is_finished());
            starts.push(handle);
            drop(starts);
            drop(map);
        }
    }
    fn open_symbols(
        &self,
        server: &Path,
        language: Lang,
        file: &Path,
        text: &str,
        deadline: Instant,
    ) -> Result<Arc<Client>, String> {
        if language == Lang::Vue {
            let ts = self
                .client(server, semantic(language), deadline)
                .map_err(|e| e.to_string())?;
            ts.sync_open().map_err(|e| e.to_string())?;
            ts.open(file, text).map_err(|e| e.to_string())?;
        }
        let client = self
            .client(server, language, deadline)
            .map_err(|e| e.to_string())?;
        client.open(file, text).map_err(|e| e.to_string())?;
        Ok(client)
    }
    pub fn call(&self, name: &str, args: Option<&Value>) -> Result<String, String> {
        match name {
            "symbols" => self.symbols(args),
            "find_symbol" => self.find_symbol(args),
            "references" => self.references(args),
            "diagnostics" => self.diagnostics(args),
            "replace_symbol" => self.replace_symbol(args),
            "insert" => self.insert(args),
            "rename" => self.rename(args),
            _ => Err(format!("unknown tool {name}")),
        }
    }
    pub fn symbols(&self, args: Option<&Value>) -> Result<String, String> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(45);
        let raw = args
            .and_then(|v| v.str_at("path"))
            .ok_or("path must be a string")?;
        let depth = match args.and_then(|v| v.get("depth")) {
            None => 2,
            Some(Value::Num(n)) if n.is_finite() && *n >= 1.0 && n.fract() == 0.0 => {
                (*n as usize).min(128)
            }
            _ => return Err("depth must be an integer of at least 1".into()),
        };
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let file = checked_path(root, raw)?;
        let language = file_language(&file)?;
        let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
        let text = String::from_utf8(bytes).map_err(|_| format!("{raw} is not UTF-8"))?;
        let (server, missing) = server_root(&file, root, language);
        let client = self.open_symbols(&server, language, &file, &text, deadline)?;
        let result = client.symbols(&file, deadline).map_err(|e| match e {
            Error::Timeout => format!(
                "{} is still starting ({}, {} s so far); call again",
                language.display(),
                client.status_text(),
                started.elapsed().as_secs()
            ),
            _ => e.to_string(),
        })?;
        Ok(format_symbols(
            &relative(root, &file),
            text.lines().count(),
            missing,
            &normalize_symbols(result, language),
            depth,
            language,
        ))
    }
    pub fn find_symbol(&self, args: Option<&Value>) -> Result<String, String> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(45);
        let name = args
            .and_then(|v| v.str_at("name"))
            .ok_or("name must be a string")?;
        let raw = match args.and_then(|v| v.get("path")) {
            None => None,
            Some(Value::Str(s)) => Some(s.as_str()),
            _ => return Err("path must be a string".into()),
        };
        let substring = bool_arg(args, "substring")?;
        let body = bool_arg(args, "body")?;
        let max = positive_arg(args, "max", 20)?;
        let filter = match args.and_then(|v| v.get("kind")) {
            None => None,
            Some(Value::Str(k)) if FILTER_KINDS.contains(&k.as_str()) => Some(k.as_str()),
            _ => return Err(format!("kind must be one of: {}", FILTER_KINDS.join(", "))),
        };
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let file = match raw {
            Some(raw) => checked_entry(root, raw)?,
            None => root.clone(),
        };
        if file.is_dir() {
            let mut trees = BTreeMap::new();
            let mut notices = Vec::new();
            let mut limited = false;
            let mut answered = false;
            let mut refused = Vec::new();
            for language in Lang::ALL {
                if scan_sources(&file, language).is_empty() {
                    continue;
                }
                let (server, missing) = server_root(&file, root, language);
                if let Some(notice) = clangd_notice(language, &server) {
                    notices.push(notice.to_owned());
                }
                // pyright searches the folder it was started in without a config file (a
                // repository without pyproject.toml, measured), so Python is searched; a
                // server of any other language answers nothing without its project file.
                if missing && language != Lang::Python {
                    // Otherwise the search answers "0 matches" as if these files held nothing.
                    notices.push(format!(
                        "{} files have no project file above them ({}), so they were not searched by name; give path to read one file's symbols",
                        files_word(language),
                        language.markers().join(", ")
                    ));
                    continue;
                }
                // A file another program created, changed or deleted since the server
                // started is announced here, before the search (§3.5).
                let client = match self.cross_file_client(&server, language, deadline) {
                    Ok(c) => c,
                    Err(message) if message.contains(" was not found. Install it with:") => {
                        notices.push(format!(
                            "{} was not found: {} files were not searched",
                            language.display(),
                            files_word(language)
                        ));
                        continue;
                    }
                    // One language that cannot answer does not take the others with it; one
                    // that is still starting is asked again.
                    Err(e) if e.contains("call again") => return Err(e),
                    Err(e) => {
                        refused.push(e.clone());
                        notices.push(format!(
                            "{} files were not searched: {e}",
                            files_word(language)
                        ));
                        continue;
                    }
                };
                answered = true;
                // Without a project model the workspace search answers nothing; a file's own
                // symbols still come from its outline, so the agent is pointed at `path`.
                if let Some(problem) = client.model_problem() {
                    notices.push(format!(
                        "{problem}. Its files were not searched by name; give path to read one file's symbols"
                    ));
                    continue;
                }
                client.sync_open().map_err(|e| e.to_string())?;
                if language == Lang::TypeScript
                    && !client.has_open_documents()
                    && let Some(source) = scan_sources(&server, language).first()
                    && let Ok(text) = std::fs::read_to_string(source)
                {
                    client.open(source, &text).map_err(|e| e.to_string())?;
                }
                let query = name
                    .trim_start_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("");
                let workspace = if language == Lang::Vue {
                    Value::Null
                } else {
                    client
                        .request(
                            "workspace/symbol",
                            crate::lsp::obj(vec![("query", crate::lsp::s(query))]),
                            deadline.saturating_duration_since(Instant::now()),
                        )
                        .map_err(|e| e.to_string())?
                };
                limited |= language
                    .limit()
                    .is_some_and(|n| workspace.as_array().is_some_and(|a| a.len() >= n));
                let encoding = lock(&client.encoding).clone();
                let paths = if language == Lang::Vue {
                    let query = query.to_lowercase();
                    let mut paths: Vec<_> = scan_sources(&file, language)
                        .into_iter()
                        .filter(|p| {
                            std::fs::read_to_string(p)
                                .is_ok_and(|s| s.to_lowercase().contains(&query))
                        })
                        .collect();
                    // ponytail: directory search examines at most 64 matching Vue files.
                    if paths.len() > 64 {
                        limited = true;
                        paths.truncate(64);
                    }
                    paths
                } else {
                    workspace_files(root, &file, &workspace, language)
                        .into_values()
                        .collect()
                };
                for path in paths {
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout.to_string());
                    }
                    let mut loading = None;
                    let entry = canonical(&path)
                        .ok()
                        .filter(|p| contains(root, p) && contains(&file, p))
                        .and_then(|actual| {
                            let text = std::fs::read_to_string(&actual).ok()?;
                            self.open_symbols(&server, language, &actual, &text, deadline)
                                .ok()?;
                            let tree = client
                                .symbols(&actual, deadline)
                                .map_err(|e| {
                                    if let Error::Loading(message) = e {
                                        loading = Some(message);
                                    }
                                })
                                .ok()?;
                            tree.as_array()?;
                            Some((normalize_symbols(tree, language), text, encoding.clone()))
                        });
                    if let Some(message) = loading {
                        return Err(message);
                    }
                    trees.insert(path, entry);
                }
            }
            if !answered && let Some(why) = refused.into_iter().next() {
                return Err(why);
            }
            let (mut output, bodies) =
                format_directory_trees(root, &trees, name, substring, filter, max, body, limited);
            self.remember_bodies(&bodies);
            for notice in notices {
                output.push('\n');
                output.push_str(&notice);
            }
            return Ok(output);
        }
        let language = file_language(&file)?;
        let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        let (server, _) = server_root(&file, root, language);
        let client = self.open_symbols(&server, language, &file, &text, deadline)?;
        let tree = normalize_symbols(
            client.symbols(&file, deadline).map_err(|e| e.to_string())?,
            language,
        );
        let encoding = lock(&client.encoding).clone();
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap_or(&[]),
            &mut Vec::new(),
            name,
            substring,
            filter,
            &mut found,
            language,
            &encoding,
        );
        let (output, bodies) = render_found(&relative(root, &file), &text, &found, max, body);
        self.remember_file(&file, &bodies);
        Ok(output)
    }
    pub fn diagnostics(&self, args: Option<&Value>) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(45);
        let raw = args
            .and_then(|v| v.str_at("path"))
            .ok_or("path must be a string")?;
        let errors_only = bool_arg(args, "errors_only")?;
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let file = checked_path(root, raw)?;
        let language = file_language(&file)?;
        let (server, _) = server_root(&file, root, language);
        let client = self
            .client(&server, semantic(language), deadline)
            .map_err(|e| e.to_string())?;
        client.wait_loaded(deadline)?;
        client.refresh_database();
        let sent_at = Instant::now();
        let before_sync = push_count(&client, &file);
        let changed = client.sync_open().map_err(|e| e.to_string())?;
        let sent_sync = changed.iter().any(|p| p == &file);
        let before_open = push_count(&client, &file);
        let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        let sent_open = client.open(&file, &text).map_err(|e| e.to_string())?;
        // sync_open can be published before the counter is read, so that send uses the earlier value.
        let before = if sent_sync { before_sync } else { before_open };
        let text_sent = sent_sync || sent_open;
        // Intelephense diagnoses at once when told of a save (§3.5): one is told of when the
        // text was sent or no current diagnosis of the file's text is held.
        let text_sent = if language == Lang::Php {
            intelephense_edit(&client, &file, text_sent, deadline)
        } else {
            text_sent
        };
        if language == Lang::Dart {
            // The analysis server publishes only files whose diagnostics changed, so no push
            // is not "not ready": an analysis run that ended after the text was sent is the answer.
            if text_sent && !analysis_ended_since(&client, sent_at, deadline) {
                return Err(diagnostics_not_ready(language.display()));
            }
            let (_, stored) = push_snapshot(&client, &file);
            return Ok(format_diagnostics(
                &relative(root, &file),
                &text,
                &lock(&client.encoding),
                &[],
                &stored,
                errors_only,
                language.display(),
            ));
        }
        let result = if language == Lang::Vue {
            Err(Error::Rpc(-32601, "not supported".into()))
        } else {
            pull_diagnostic(&client, &file, deadline)
        };
        if language == Lang::Vue {
            let items = tsserver_diagnostics(&client, &file, deadline).ok_or_else(|| {
                diagnostics_not_ready("typescript-language-server + @vue/typescript-plugin")
            })?;
            return Ok(format_diagnostics(
                &relative(root, &file),
                &text,
                &lock(&client.encoding),
                &items,
                &[],
                errors_only,
                "typescript-language-server + @vue/typescript-plugin",
            ));
        }
        if language == Lang::Rust {
            let report = result.map_err(|e| format!("diagnostics not ready: {e}; call again"))?;
            let items = if report.str_at("kind") == Some("full") {
                report.get("items").and_then(Value::as_array)
            } else {
                None
            }
            .ok_or("diagnostics not ready: invalid full report; call again")?;
            let state = lock(&client.state);
            let pushed = state
                .diagnostics
                .get(&file)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let label = diagnostic_label(language, state.flycheck);
            return Ok(format_diagnostics(
                &relative(root, &file),
                &text,
                &lock(&client.encoding),
                items,
                pushed,
                errors_only,
                &label,
            ));
        }
        let (pulled, pushed) =
            pushed_or_pulled(text_sent, before, &result, &client, &file, deadline)
                .map_err(|()| diagnostics_not_ready(language.display()))?;
        let encoding = lock(&client.encoding).clone();
        // "No errors" would read as a clean bill of health from a linter that never ran.
        let label = if language == Lang::Bash && lock(&client.state).shellcheck_missing {
            format!(
                "{}; shellcheck was not found, so nothing was linted",
                language.display()
            )
        } else {
            language.display().to_owned()
        };
        Ok(format_diagnostics(
            &relative(root, &file),
            &text,
            &encoding,
            &pulled,
            &pushed,
            errors_only,
            &label,
        ))
    }
    pub fn references(&self, args: Option<&Value>) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(45);
        let name = args
            .and_then(|v| v.str_at("name"))
            .ok_or("name must be a string")?;
        let raw = args
            .and_then(|v| v.str_at("path"))
            .ok_or("path must be a string")?;
        let line = if args.and_then(|v| v.get("line")).is_some() {
            Some(positive_arg(args, "line", 1)? as u64)
        } else {
            None
        };
        let max = positive_arg(args, "max", 100)?;
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let file = checked_path(root, raw)?;
        let language = file_language(&file)?;
        let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        let (server, _) = server_root(&file, root, language);
        let client = self.open_symbols(&server, language, &file, &text, deadline)?;
        let tree = normalize_symbols(
            client.symbols(&file, deadline).map_err(|e| e.to_string())?,
            language,
        );
        let encoding = lock(&client.encoding).clone();
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap_or(&[]),
            &mut Vec::new(),
            name,
            false,
            None,
            &mut found,
            language,
            &encoding,
        );
        let selected = select_candidate(&found, name, raw, line)?;
        // A file another program created, changed or deleted since the last call is
        // announced here, before the server is asked for uses (§3.5).
        let client = self.cross_file_client(&server, semantic(language), deadline)?;
        if let Some(problem) = client.model_problem() {
            return Err(problem);
        }
        client.sync_open().map_err(|e| e.to_string())?;
        let current = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        client.open(&file, &current).map_err(|e| e.to_string())?;
        // Intelephense leaves the `use Ns\Name;` lines out of an answer without the
        // declaration (measured: 1 of 3 files), so for PHP the declaration is asked for
        // too and taken out below.
        let declaration = (language == Lang::Php)
            .then(|| selected.span.as_ref().map(|span| span.selection))
            .flatten();
        let result = client
            .references(
                &file,
                selected.position.clone(),
                deadline,
                declaration.is_some(),
            )
            .map_err(|e| e.to_string())?;
        let mut inside: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        let mut outside = BTreeSet::new();
        let mut first_outside = None;
        for location in result.as_array().unwrap_or(&[]) {
            let Some(uri) = location.str_at("uri") else {
                continue;
            };
            let Some(path) = crate::lsp::decode_file_uri(uri) else {
                let key = (
                    uri.to_string(),
                    number(
                        location
                            .get("range")
                            .and_then(|r| r.get("start"))
                            .and_then(|s| s.get("line")),
                    ),
                );
                if outside.insert(key) && first_outside.is_none() {
                    first_outside = Some(uri.to_string());
                }
                continue;
            };
            // The declaration itself is not a reference.
            if declaration.is_some_and(|selection| is_declaration(location, &file, selection)) {
                continue;
            }
            let line = number(
                location
                    .get("range")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line")),
            )
            .saturating_add(1);
            if let Some(rel) = inside_root(root, &path) {
                inside.entry(rel).or_default().insert(line);
            } else {
                let p = path.to_string_lossy().replace('\\', "/");
                if outside.insert((p.clone(), line)) && first_outside.is_none() {
                    first_outside = Some(p);
                }
            }
        }
        let mut refs = Vec::new();
        for (path, lines) in inside {
            let absolute = root.join(&path);
            let text = std::fs::read_to_string(&absolute).unwrap_or_default();
            let tree = if Lang::from_path(&absolute) == Some(language) {
                let (ref_root, _) = server_root(&absolute, root, language);
                self.open_symbols(&ref_root, language, &absolute, &text, deadline)
                    .ok()
                    .and_then(|c| c.symbols_now(&absolute, deadline).ok())
                    .map(|t| normalize_symbols(t, language))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let source: Vec<_> = text.lines().collect();
            for line in lines {
                refs.push(Reference {
                    path: path.clone(),
                    line,
                    enclosing: enclosing_symbol(&tree, line),
                    text: source
                        .get(line.saturating_sub(1) as usize)
                        .unwrap_or(&"")
                        .to_string(),
                });
            }
        }
        let mut output = format_references(
            &selected.path,
            &refs,
            outside.len(),
            first_outside.as_deref(),
            max,
        );
        let gaps = bash_gaps(language, &client, root);
        for notice in [clangd_notice(language, &server).map(str::to_owned), gaps]
            .into_iter()
            .flatten()
        {
            output.push('\n');
            output.push_str(&notice);
        }
        Ok(output)
    }
    pub fn rename(&self, args: Option<&Value>) -> Result<String, String> {
        let name = args
            .and_then(|v| v.str_at("name"))
            .ok_or("name must be a string")?;
        let raw = args
            .and_then(|v| v.str_at("path"))
            .ok_or("path must be a string")?;
        let new_name = args
            .and_then(|v| v.str_at("new_name"))
            .ok_or("new_name must be a string")?;
        if new_name.is_empty() || new_name.chars().any(char::is_whitespace) {
            return Err("new_name must be non-empty and contain no whitespace".into());
        }
        let line = if args.and_then(|v| v.get("line")).is_some() {
            Some(positive_arg(args, "line", 1)? as u64)
        } else {
            None
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let _guard = self.shared.writes.acquire(root, deadline)?;
        let file = checked_path(root, raw)?;
        let language = file_language(&file)?;
        let (_, text) = crate::edit::read_source(&file)?;
        let (server, _) = server_root(&file, root, language);
        let symbol_client = self.open_symbols(&server, language, &file, &text, deadline)?;
        let rename_provider = symbol_client
            .rename_provider
            .load(std::sync::atomic::Ordering::SeqCst);
        // PHP is the one language with a rename of its own below (§3.7).
        if !rename_provider && language != Lang::Php {
            return Err(format!(
                "not renamed: {} offers no rename; nothing was changed",
                language.display()
            ));
        }
        let tree = normalize_symbols(
            symbol_client
                .symbols(&file, deadline)
                .map_err(|e| e.to_string())?,
            language,
        );
        let encoding = lock(&symbol_client.encoding).clone();
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap_or(&[]),
            &mut Vec::new(),
            name,
            false,
            None,
            &mut found,
            language,
            &encoding,
        );
        let selected = select_candidate(&found, name, raw, line)?;
        // A file another program created, changed or deleted since the last call is
        // announced here, and the server must see the units of files changed since the
        // last call, before it computes the edit (§3.5).
        let client = self
            .cross_file_client(&server, semantic(language), deadline)
            .map_err(|e| format!("not renamed: {e}"))?;
        if let Some(problem) = client.model_problem() {
            return Err(format!("not renamed: {problem}"));
        }
        client.sync_open().map_err(|e| e.to_string())?;
        let (_, text) = crate::edit::read_source(&file)?;
        client.open(&file, &text).map_err(|e| e.to_string())?;
        let selection = selected
            .span
            .as_ref()
            .ok_or("not renamed: no selection range")?
            .selection;
        let (start, end) = crate::edit::range_bytes(&text, selection, &encoding)?;
        let old_name = rename_target(&text[start..end], language);
        if old_name.is_empty() {
            return Err("not renamed: empty selection".into());
        }
        // Intelephense selects `$name`; a new name given without its `$` would not be a variable.
        let new_name =
            if language == Lang::Php && old_name.starts_with('$') && !new_name.starts_with('$') {
                format!("${new_name}")
            } else {
                new_name.to_owned()
            };
        let renamed = if rename_provider {
            Renamed {
                files: self.rename_by_server(
                    root,
                    &client,
                    language,
                    &file,
                    &selected.position,
                    old_name,
                    &new_name,
                    &encoding,
                    deadline,
                )?,
                notes: Vec::new(),
                moved: None,
                member: None,
                selection: None,
            }
        } else {
            // The free Intelephense renames nothing itself: one edit per reference (§3.7).
            self.rename_by_references(
                root,
                &client,
                language,
                &file,
                tree.as_array().unwrap_or(&[]),
                selected,
                old_name,
                &new_name,
                &encoding,
                deadline,
            )?
        };
        self.commit_rename(
            root,
            &server,
            language,
            &client,
            renamed,
            &selected.path,
            &new_name,
            &file,
            deadline,
            old_name,
        )
    }
    /// §3.7 steps 2 to 5 with a server that renames: prepare, ask, check the whole edit.
    #[allow(clippy::too_many_arguments)]
    fn rename_by_server(
        &self,
        root: &Path,
        client: &Arc<Client>,
        language: Lang,
        file: &Path,
        position: &Value,
        old_name: &str,
        new_name: &str,
        encoding: &str,
        deadline: Instant,
    ) -> Result<Vec<RenameFile>, String> {
        let params = crate::lsp::obj(vec![
            (
                "textDocument",
                crate::lsp::obj(vec![("uri", crate::lsp::s(&crate::lsp::uri(file)))]),
            ),
            ("position", position.clone()),
        ]);
        match if language == Lang::Kotlin {
            Ok(Value::Bool(true))
        } else {
            client.rename_request("textDocument/prepareRename", params.clone(), deadline)
        } {
            Ok(Value::Null) => {
                // bash-language-server refuses what it found no use of: a function that only
                // files with a computed `source` call, for instance.
                let why = bash_gaps(language, client, root)
                    .map(|g| format!(" ({g})"))
                    .unwrap_or_default();
                return Err(format!(
                    "not renamed: the language server refuses to rename this{why}"
                ));
            }
            Err(Error::Rpc(-32601, _)) | Ok(_) => {}
            Err(Error::Rpc(_, message)) => return Err(format!("not renamed: {message}")),
            Err(e) => return Err(format!("not renamed: {e}")),
        }
        let mut rename_params = match params {
            Value::Obj(v) => v,
            _ => unreachable!(),
        };
        rename_params.push(("newName".into(), crate::lsp::s(new_name)));
        let rename_params = Value::Obj(rename_params);
        let mut retry = false;
        let files = loop {
            let result = client
                .rename_request("textDocument/rename", rename_params.clone(), deadline)
                .map_err(|e| format!("not renamed: {e}"))?;
            let files = rename_files(root, client, &result, encoding, None)?;
            let mismatch = files.iter().find_map(|f| {
                f.edits.iter().find_map(|e| {
                    let (a, b) = crate::edit::range_bytes(&f.text, e.range, encoding).ok()?;
                    let actual = &f.text[a..b];
                    // kotlin-lsp sends the smallest difference ("ing" → ""), not the whole name.
                    let word = |c: char| c.is_alphanumeric() || c == '_';
                    let left = f.text[..a].trim_end_matches(word).len();
                    let right = b + f.text[b..].len() - f.text[b..].trim_start_matches(word).len();
                    if actual == old_name
                        || (actual.contains(old_name)
                            && actual.replace(old_name, new_name) == e.new_text)
                        || (&f.text[left..right] == old_name
                            && format!("{}{}{}", &f.text[left..a], e.new_text, &f.text[b..right])
                                == new_name)
                    {
                        None
                    } else {
                        Some((f, e))
                    }
                })
            });
            if let Some((f, e)) = mismatch {
                if retry {
                    return Err(format!(
                        "not renamed: the language server's edit does not match {}:{}; nothing was changed",
                        f.rel,
                        e.range.start.line + 1
                    ));
                }
                for f in &files {
                    client
                        .open(&f.file, &f.text)
                        .map_err(|e| format!("not renamed: {e}"))?;
                }
                retry = true;
            } else {
                break files;
            }
        };
        Ok(files)
    }
    /// PHP with a server that offers no rename (§3.7): one edit per reference, planned from
    /// text in `php`, then through the path every rename takes. The notes are added to the
    /// answer.
    #[allow(clippy::too_many_arguments)]
    fn rename_by_references(
        &self,
        root: &Path,
        client: &Arc<Client>,
        language: Lang,
        file: &Path,
        tree: &[Value],
        selected: &Found,
        old_name: &str,
        new_name: &str,
        encoding: &str,
        deadline: Instant,
    ) -> Result<Renamed, String> {
        let refuse = |why: String| format!("not renamed: {why}; nothing was changed");
        let variable = matches!(selected.kind, "variable" | "field");
        let old = old_name.trim_start_matches('$');
        let new = new_name.trim_start_matches('$');
        crate::php::check_new_name(new).map_err(&refuse)?;
        if selected.kind == "method" && crate::php::magic(old) {
            return Err(refuse(format!(
                "{old} is a magic method: PHP calls it by that name"
            )));
        }
        if crate::php::same_name(old, new, variable) {
            return Err(refuse(format!("the new name is the old one, {new}")));
        }
        let selection = selected
            .span
            .as_ref()
            .ok_or_else(|| refuse("no selection range".into()))?
            .selection;
        if let Some(hit) =
            self.php_scope_collision(root, client, tree, file, selected, new, variable, deadline)?
        {
            return Err(refuse(hit));
        }
        // After the index (waited for above): every use, the declaration included.
        let locations = client
            .references(file, selected.position.clone(), deadline, true)
            .map_err(|e| refuse(e.to_string()))?;
        let locations = locations.as_array().unwrap_or(&[]);
        let plan = crate::php::plan(
            locations,
            root,
            file,
            selection,
            old,
            new,
            encoding,
            // A regular file below the root, at most 8 MB (tools::project_text).
            |path| project_text(root, path),
        )
        .map_err(&refuse)?;
        let mut notes = Vec::new();
        if selected.kind == "method" {
            let mut walk = PhpWalk {
                root,
                language,
                client: client.clone(),
                encoding,
                old,
                marked: php_marked(locations),
                deadline,
                classes: 0,
            };
            notes.extend(walk.hierarchy(self, file, tree, selected)?);
        }
        // Through the path every rename takes: path checks, atomic writes, diagnostics.
        let mut changes = Vec::new();
        for (path, edits) in &plan.edits {
            let list = edits
                .iter()
                .map(|e| {
                    crate::lsp::obj(vec![
                        ("range", range_value(e.range)),
                        ("newText", crate::lsp::s(&e.new_text)),
                    ])
                })
                .collect();
            changes.push((crate::lsp::uri(path), Value::Arr(list)));
        }
        let result = Value::Obj(vec![("changes".into(), Value::Obj(changes))]);
        let files = rename_files(root, client, &result, encoding, Some(&plan.texts))?;
        notes.push(format!(
            "built from references: {} offers no rename",
            language.display()
        ));
        // The file of a class-like that carries the old name is renamed with it, in the
        // same all-or-nothing operation; one that does not keeps its name (§3.7 step 8).
        let mut moved = None;
        if crate::php::class_like(selected.kind) {
            match crate::php::moved_file(file, old, new) {
                Ok(Some(to)) => {
                    notes.push(format!(
                        "file: {} → {}",
                        relative(root, file),
                        relative(root, &to)
                    ));
                    let others = other_class_likes(tree, old);
                    if !others.is_empty() {
                        notes.push(format!(
                            "the file also declares {}; it is renamed all the same",
                            others.join(", ")
                        ));
                    }
                    moved = Some(FileMove {
                        from_rel: relative(root, file),
                        to_rel: relative(root, &to),
                        from: file.to_path_buf(),
                        to,
                    });
                }
                Ok(None) => notes.push(format!(
                    "the file is not renamed, its name is not the class's: {}",
                    relative(root, file)
                )),
                Err(why) => return Err(refuse(why)),
            }
        }
        if !plan.left.is_empty() {
            notes.push(format!(
                "left alone, the range holds another name (an alias, or another spelling): {}",
                plan.left
                    .iter()
                    .map(|l| format!("{}:{} `{}`", relative(root, &l.path), l.line, l.text))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Ok(Renamed {
            files,
            notes,
            moved,
            member: matches!(selected.kind, "method" | "field" | "constant")
                .then(|| selected.kind.to_owned()),
            selection: Some(selection),
        })
    }
    /// Whether `new` already names a symbol beside `selected` in its scope: the siblings in
    /// the file's tree, then what `workspace/symbol` knows in the same namespace.
    #[allow(clippy::too_many_arguments)]
    fn php_scope_collision(
        &self,
        root: &Path,
        client: &Arc<Client>,
        tree: &[Value],
        file: &Path,
        selected: &Found,
        new: &str,
        variable: bool,
        deadline: Instant,
    ) -> Result<Option<String>, String> {
        let Some((found, siblings, above)) = php_locate(tree, &mut Vec::new(), &selected.path)
        else {
            return Ok(None);
        };
        let container = above.join("\\");
        let scope = || {
            if container.is_empty() {
                "in the global namespace".to_owned()
            } else {
                format!("in {container}")
            }
        };
        if let Some(hit) = crate::php::collision(
            siblings.iter().filter(|s| !std::ptr::eq(*s, found)),
            new,
            variable,
        ) {
            let line = number(
                hit.get("selectionRange")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line")),
            ) + 1;
            return Ok(Some(format!(
                "{new} already names a {} {} ({}:{line})",
                kind(number(hit.get("kind"))),
                scope(),
                relative(root, file)
            )));
        }
        if variable {
            return Ok(None);
        }
        let timeout = deadline.saturating_duration_since(Instant::now());
        let items = client
            .request(
                "workspace/symbol",
                crate::lsp::obj(vec![("query", crate::lsp::s(new))]),
                timeout,
            )
            .unwrap_or(Value::Null);
        if let Some(hit) = items
            .as_array()
            .and_then(|items| crate::php::taken(items, &container, new, variable))
        {
            let where_ = hit
                .get("location")
                .and_then(|l| l.str_at("uri"))
                .and_then(crate::lsp::decode_file_uri)
                .map(|p| inside_root(root, &p).unwrap_or_else(|| p.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "no file".into());
            return Ok(Some(format!(
                "{new} already names a {} {} ({})",
                kind(number(hit.get("kind"))),
                scope(),
                where_
            )));
        }
        Ok(None)
    }
    /// §3.7 steps 6 and 7: diagnostics before, every file written (and the file of a
    /// class-like renamed), diagnostics after.
    #[allow(clippy::too_many_arguments)]
    fn commit_rename(
        &self,
        root: &Path,
        server: &Path,
        language: Lang,
        client: &Arc<Client>,
        Renamed {
            mut files,
            mut notes,
            moved,
            member,
            selection,
        }: Renamed,
        name_path: &str,
        new_name: &str,
        declaring: &Path,
        deadline: Instant,
        old_name: &str,
    ) -> Result<String, String> {
        // Every file gets its new text before any is checked: one file's errors depend on the others.
        // clangd builds a source file against the headers it holds as open text: headers go first.
        // Intelephense publishes a use site's diagnostics before it reads a renamed declaration
        // that reaches it later (measured): the declaring file goes first.
        let header = |f: &RenameFile| {
            let ext = f.file.extension().and_then(|e| e.to_str()).unwrap_or("");
            matches!(ext, "h" | "hpp" | "hh" | "hxx")
        };
        let declares = |f: &RenameFile| f.file == declaring;
        let mut order: Vec<usize> = (0..files.len()).collect();
        order.sort_by_key(|i| {
            let f = &files[*i];
            (!declares(f), !header(f))
        });
        // The file of a renamed class-like is at its new path from the move on: the
        // server's pushes for it come under the new URI.
        let serving = |file: &Path| -> PathBuf {
            match &moved {
                Some(moved) if moved.from == file => moved.to.clone(),
                _ => file.to_path_buf(),
            }
        };
        // The diagnostics before and after the writes share one budget (§3.7 step 6): a
        // rename of dozens of files would else spend the whole deadline on them. The files
        // past it are reported as not checked, and the writes are complete either way.
        let diagnostics_start = Instant::now();
        let mut before = vec![None; files.len()];
        // Opened together, then waited for one after the other: Intelephense diagnoses each
        // open document in one go, so one save is told of for all (one file at a time took
        // 2.1 s each: half of a small rename's time).
        let mut opened = Vec::new();
        for &i in order.iter().take(DIAGNOSTICS_FILES) {
            let f = &files[i];
            let pushes = push_count(client, &f.file);
            let sent_at = Instant::now();
            let sent = client
                .open(&f.file, &f.text)
                .map_err(|e| format!("not renamed: {e}"))?;
            opened.push((i, pushes, sent, sent_at));
        }
        let before_end = (diagnostics_start + DIAGNOSTICS_BUDGET / 2).min(deadline);
        if language == Lang::Php {
            // Intelephense diagnoses at once when told of a save (§3.5): a file whose text
            // was just sent, or that holds no current diagnosis, is diagnosed by the one
            // didSave; a file already diagnosed for its text, with the symbols read since,
            // needs nothing.
            let waiting: Vec<usize> = opened
                .iter()
                .filter(|(i, _, sent, _)| {
                    *sent || intelephense_stored(client, &files[*i].file).is_none()
                })
                .map(|(i, _, _, _)| *i)
                .collect();
            if !waiting.is_empty() {
                // The one save diagnoses every open document, each with the symbols the
                // server holds of the others: those of the texts just sent are read first.
                client.take_symbols(before_end, None);
                // The saved document itself is not diagnosed again when the server holds a
                // diagnosis of its text (made, say, when its index run ended): its text is
                // sent again, unchanged (Client::touch), so that it is.
                if !opened
                    .iter()
                    .any(|(i, _, sent, _)| *i == waiting[0] && *sent)
                {
                    let _ = client.touch(&files[waiting[0]].file);
                }
                intelephense_saved(client, &files[waiting[0]].file);
                for &i in &waiting {
                    before[i] = intelephense_diagnostics(client, &files[i].file, before_end);
                }
            }
            for (i, _, sent, _) in &opened {
                if !*sent && before[*i].is_none() {
                    before[*i] = intelephense_stored(client, &files[*i].file);
                }
            }
        } else {
            for (i, pushes, sent, sent_at) in opened {
                before[i] = current_diagnostics(
                    client,
                    &files[i].file,
                    language,
                    sent,
                    pushes,
                    sent_at,
                    before_end,
                );
            }
        }
        if Instant::now() >= deadline {
            return Err("not renamed: deadline exceeded; nothing was changed".into());
        }
        let mut written: Vec<usize> = Vec::new();
        for (i, f) in files.iter().enumerate() {
            if let Err(e) = crate::edit::write_atomic(&f.file, f.bom, &f.new_text, &f.fingerprint) {
                let (restored, failed) = undo_rename(&files, &written, None);
                let suffix = restore_note(&restored, &failed);
                return Err(format!("not renamed: {}: {e:?}{suffix}", f.rel));
            }
            written.push(i);
        }
        // The file of a renamed class-like: a plain rename in the same folder, which keeps
        // the mode; no git, no index. From here on the declaring file is its new path.
        let moved_index = moved
            .as_ref()
            .and_then(|m| files.iter().position(|f| f.file == m.from));
        if let Some(moved) = &moved {
            if let Err(e) = crate::edit::move_file(&moved.from, &moved.to) {
                let (restored, failed) = undo_rename(&files, &written, None);
                let suffix = restore_note(&restored, &failed);
                return Err(format!(
                    "not renamed: {} → {}: {e}{suffix}",
                    moved.from_rel, moved.to_rel
                ));
            }
            if let Some(i) = moved_index {
                files[i].rel = moved.to_rel.clone();
            }
        }
        // tocapu's own edit: the index of these files is brought up to date in the background.
        client.reindex_later();
        let mut sends = vec![(0, false, Instant::now()); files.len()];
        for &i in &order {
            let f = &files[i];
            // The file of a renamed class-like is told to the server with its move, below.
            if moved_index == Some(i) {
                continue;
            }
            let pushes = push_count(client, &f.file);
            let sent_at = Instant::now();
            let sent = client.open(&f.file, &f.new_text).unwrap_or(false);
            if Lang::from_path(&f.file) == Some(Lang::Vue) {
                let (vue_root, _) = server_root(&f.file, root, Lang::Vue);
                if let Ok(vue) = self.client(&vue_root, Lang::Vue, deadline) {
                    let _ = vue.open(&f.file, &f.new_text);
                }
            }
            // Intelephense diagnoses every open document on one didSave: one, below.
            if language != Lang::Php {
                client.saved(&f.file);
            }
            sends[i] = (pushes, sent, sent_at);
        }
        if let Some(moved) = &moved {
            // didClose the old document, deleted + created to the server, wait for the
            // index, didOpen the new one (Client::file_moved).
            let text = moved_index
                .map(|i| files[i].new_text.as_str())
                .unwrap_or("");
            if let Err(e) = client.file_moved(&moved.from, &moved.to, text, deadline) {
                let (restored, failed) = undo_rename(&files, &written, Some(moved));
                let suffix = restore_note(&restored, &failed);
                return Err(format!("not renamed: {e}{suffix}"));
            }
            if let Some(i) = moved_index {
                sends[i] = (push_count(client, &moved.to), true, Instant::now());
            }
        }
        if language == Lang::Php {
            // The save diagnoses every open document, each with the symbols the server
            // holds of the others, in the order it opened them (its `refreshOpenDocuments`):
            // a use site diagnosed before a renamed declaration was read again reported
            // the old name as missing (measured: 17 false errors after a rename of a
            // constant over 45 files). So the server reads every changed file's symbols
            // first (an outline request each, Client::take_symbols), then is told of the
            // save.
            client.take_symbols(deadline, None);
            client.saved(&serving(declaring));
        }
        let mut after = vec![None; files.len()];
        // The scan for the old name (below) reads the files as written and needs nothing
        // from the server: it runs while the server diagnoses.
        let scan_root = root.to_path_buf();
        let scan_name = old_name.trim_start_matches('$').to_owned();
        let scan_fallback = scan_name.clone();
        let old_file_name = moved
            .as_ref()
            .and_then(|m| m.from.file_name().and_then(|n| n.to_str()))
            .map(str::to_owned);
        let scan_file = old_file_name.clone();
        let scan = std::thread::spawn(move || {
            scan_names(
                &scan_root,
                language,
                &scan_name,
                member.as_deref(),
                scan_file.as_deref(),
            )
        });
        // The save diagnoses the declaring file first and then the other open documents,
        // all with the symbols read since (Client::take_symbols): every push after it is
        // an answer (intelephense_diagnostics).
        for &i in order.iter().take(DIAGNOSTICS_FILES) {
            let (pushes, sent, sent_at) = sends[i];
            let path = serving(&files[i].file);
            after[i] = if language == Lang::Php {
                intelephense_diagnostics(
                    client,
                    &path,
                    (diagnostics_start + DIAGNOSTICS_BUDGET).min(deadline),
                )
            } else {
                current_diagnostics(
                    client,
                    &path,
                    language,
                    sent,
                    pushes,
                    sent_at,
                    (diagnostics_start + DIAGNOSTICS_BUDGET).min(deadline),
                )
            };
        }
        // The session's "already read" state follows the file: a symbol read under the old
        // path counts as read under the new one (the edits of a rename move no line).
        let encoding = lock(&client.encoding).clone();
        if let Some(moved) = &moved
            && let Some(i) = moved_index
            && let Ok(tree) = client.symbols(&moved.to, deadline)
        {
            let tree = normalize_symbols(tree, language);
            move_seen(
                &self.seen,
                &moved.from,
                &moved.to,
                &files[i].text,
                &files[i].new_text,
                tree.as_array().unwrap_or(&[]),
                language,
                &encoding,
            );
        }

        let count: usize = files.iter().map(|f| f.edits.len()).sum();
        let mut listing = files
            .iter()
            .take(8)
            .map(|f| format!("{} {}", f.rel, f.edits.len()))
            .collect::<Vec<_>>()
            .join(" · ");
        if files.len() > 8 {
            listing.push_str(&format!(" · … {} more", files.len() - 8));
        }
        let attempted: Vec<bool> = (0..files.len())
            .map(|i| order[..DIAGNOSTICS_FILES.min(order.len())].contains(&i))
            .collect();
        let diagnostics = rename_diagnostics(language, &files, &attempted, &before, &after);
        let mut output = format!(
            "renamed {} → {}: {} edits in {} files\n  {}\n{}",
            name_path,
            new_name,
            count,
            files.len(),
            listing,
            diagnostics
        );
        if let Some(notice) = clangd_notice(language, server) {
            notes.insert(0, notice.to_owned());
        }
        // The server renames what it resolved; a mention in a comment or a string stays,
        // and so does a use it did not see. Read for, never claimed complete.
        // Intelephense selects `$name`; the scan looks for the name without it.
        let scan = scan
            .join()
            .unwrap_or_else(|_| scan_names(root, language, &scan_fallback, None, None));
        // A use of the old member name that was not edited is asked of the server first:
        // one whose definition the server gives is a use of another class's member.
        let uses = resolved_uses(
            client, root, &scan.uses, declaring, &serving, selection, &encoding, deadline,
        );
        if !uses.is_empty() {
            notes.insert(0, format_possible_uses(&uses));
        }
        if !scan.file_lines.is_empty() {
            notes.push(format_file_lines(
                old_file_name.as_deref().unwrap_or(""),
                &scan.file_lines,
            ));
        }
        let listed_elsewhere = !scan.uses.is_empty() || !scan.file_lines.is_empty();
        notes.push(format_leftovers(
            language,
            &scan.leftovers,
            listed_elsewhere,
        ));
        if let Some(note) = format_unread(&scan.unread) {
            notes.push(note);
        }
        for note in notes {
            output.push('\n');
            output.push_str(&note);
        }
        Ok(output)
    }
    pub fn replace_symbol(&self, args: Option<&Value>) -> Result<String, String> {
        self.edit(args, false)
    }
    pub fn insert(&self, args: Option<&Value>) -> Result<String, String> {
        self.edit(args, true)
    }
    fn edit(&self, args: Option<&Value>, inserting: bool) -> Result<String, String> {
        let input = parse_write(args, inserting)?;
        let deadline = Instant::now() + Duration::from_secs(45);
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let file = checked_path(root, &input.raw)?;
        let (pending, written) = {
            let _guard = self.shared.writes.acquire(&file, deadline)?;
            let pending = self.write_under_lock(&input, deadline)?;
            // Still under the lock: sent later, this text could replace that of a newer edit.
            let written = self.send_written(&pending);
            (pending, written)
        };
        let (first, last, symbol, after) = self.refine(&pending, written);
        if !inserting && !symbol.is_empty() {
            lock(&self.seen).note(&pending.file, &symbol);
        }
        Ok(format!(
            "{}\n{}",
            finish_line(&pending, first, last),
            format_edit_diagnostics(
                pending.language,
                pending.before.as_deref(),
                after.as_deref(),
                Some((first, last)),
            )
        ))
    }
    fn write_under_lock(&self, input: &WriteInput, deadline: Instant) -> Result<Pending, String> {
        let mut retry = false;
        loop {
            let attempt = self.prepare(input, deadline)?;
            match crate::edit::write_atomic(
                &attempt.pending.file,
                attempt.bom,
                &attempt.pending.composed.file,
                &attempt.fingerprint,
            ) {
                Ok(()) => {
                    attempt.pending.client.reindex_later();
                    return Ok(attempt.pending);
                }
                Err(crate::edit::WriteError::Changed) if !retry => retry = true,
                Err(crate::edit::WriteError::Changed) => {
                    return Err(format!(
                        "{} is being changed by something else; nothing was changed",
                        input.raw
                    ));
                }
                Err(crate::edit::WriteError::Failed(message)) => return Err(message),
            }
        }
    }
    fn prepare(&self, input: &WriteInput, deadline: Instant) -> Result<Attempt, String> {
        let root = self.root.as_ref().map_err(Clone::clone)?;
        let file = checked_path(root, &input.raw)?;
        let (bom, text) = crate::edit::read_source(&file)?;
        let fingerprint = crate::edit::fingerprint(&file)?;
        let language = file_language(&file)?;
        let (server, _) = server_root(&file, root, language);
        let client = self
            .client(&server, semantic(language), deadline)
            .map_err(|e| e.to_string())?;
        client.wait_loaded(deadline)?;
        client.refresh_database();
        let sent_at = Instant::now();
        let before_sync = push_count(&client, &file);
        let changed = client.sync_open().map_err(|e| e.to_string())?;
        let sent_sync = changed.iter().any(|p| p == &file);
        let before_open = push_count(&client, &file);
        let sent_open = client.open(&file, &text).map_err(|e| e.to_string())?;
        let text_sent = if language == Lang::Php {
            // Intelephense diagnoses at once when told of a save (§3.5): one is told of
            // when the text was sent or no current diagnosis of the file's text is held.
            intelephense_edit(&client, &file, sent_sync || sent_open, deadline)
        } else {
            sent_sync || sent_open
        };
        let before = current_diagnostics(
            &client,
            &file,
            language,
            text_sent,
            if sent_sync { before_sync } else { before_open },
            sent_at,
            deadline,
        );
        let symbol_client = self.open_symbols(&server, language, &file, &text, deadline)?;
        let raw_tree = symbol_client
            .symbols(&file, deadline)
            .map_err(|e| e.to_string())?;
        ensure_hierarchical(&raw_tree, &input.raw)?;
        let tree = normalize_symbols(raw_tree, language);
        let encoding = lock(&symbol_client.encoding).clone();
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap_or(&[]),
            &mut Vec::new(),
            &input.name,
            false,
            None,
            &mut found,
            language,
            &encoding,
        );
        let selected = select_candidate(&found, &input.name, &input.raw, input.line)?;
        let span = selected.span.as_ref().ok_or_else(|| {
            format!(
                "this language server gives no editable ranges for {}",
                input.raw
            )
        })?;
        let (first, last) = crate::edit::symbol_text(
            &text,
            language,
            &encoding,
            span.range,
            span.selection,
            &selected.own_name,
        )?;
        let symbol = crate::edit::line_span(&text, first, last).ok_or_else(|| {
            format!(
                "the language server and the file disagree about {}; nothing was changed",
                selected.own_name
            )
        })?;
        if input.place.is_none() {
            require_seen(
                &mut lock(&self.seen),
                &file,
                &selected.path,
                &input.raw,
                first as u64 + 1,
                last as u64 + 1,
                symbol,
            )?;
        }
        let composed = crate::edit::compose_edit(
            &text,
            first,
            last,
            &input.text,
            input.place,
            &selected.path,
            &input.raw,
        );
        if composed.count == 0 {
            return Err("text must not be empty".into());
        }
        let expected_anchor = match input.place {
            None => first,
            Some(place) => {
                crate::edit::anchor_line_after_insert(&text, first, last, place, composed.count)
            }
        };
        Ok(Attempt {
            pending: Pending {
                client,
                file,
                raw: input.raw.clone(),
                language,
                encoding,
                name: input.name.clone(),
                name_path: selected.path.clone(),
                old_first: first,
                old_last: last,
                expected_anchor,
                composed,
                place: input.place,
                deadline,
                before,
            },
            fingerprint,
            bom,
        })
    }
    /// Gives the servers the text that was just written.
    fn send_written(&self, pending: &Pending) -> Written {
        let source = crate::edit::read_source(&pending.file)
            .map(|(_, text)| text)
            .unwrap_or_else(|_| pending.composed.file.clone());
        let pushes_before = push_count(&pending.client, &pending.file);
        let sent_at = Instant::now();
        let sent = pending
            .client
            .open(&pending.file, &pending.composed.file)
            .ok();
        let mut symbol_client = None;
        if sent.is_some() {
            if pending.language == Lang::Php {
                // The save diagnoses the other open documents too, with the symbols the server
                // holds of them (Client::take_symbols); this file's are read by its own diagnosis.
                pending
                    .client
                    .take_symbols(pending.deadline, Some(&pending.file));
            }
            pending.client.saved(&pending.file);
            symbol_client = self.root.as_ref().ok().and_then(|root| {
                let (server, _) = server_root(&pending.file, root, pending.language);
                self.open_symbols(
                    &server,
                    pending.language,
                    &pending.file,
                    &pending.composed.file,
                    pending.deadline,
                )
                .ok()
            });
        }
        Written {
            source,
            pushes_before,
            sent_at,
            sent,
            symbol_client,
        }
    }
    fn refine(
        &self,
        pending: &Pending,
        written: Written,
    ) -> (usize, usize, String, Option<Vec<Value>>) {
        let Written {
            source,
            pushes_before,
            sent_at,
            sent,
            symbol_client,
        } = written;
        let fallback = (
            pending.composed.new_first,
            pending.composed.new_last,
            span_of(
                &source,
                pending.composed.new_first,
                pending.composed.new_last,
            ),
        );
        let Some(sent) = sent else {
            return (fallback.0, fallback.1, fallback.2, None);
        };
        let after = pending.before.as_ref().and_then(|_| {
            current_diagnostics(
                &pending.client,
                &pending.file,
                pending.language,
                sent,
                pushes_before,
                sent_at,
                pending.deadline,
            )
        });
        let Some(symbol_client) = symbol_client else {
            return (fallback.0, fallback.1, fallback.2, after);
        };
        let Ok(raw_tree) = symbol_client.symbols_now(&pending.file, pending.deadline) else {
            return (fallback.0, fallback.1, fallback.2, after);
        };
        if ensure_hierarchical(&raw_tree, &pending.raw).is_err() {
            return (fallback.0, fallback.1, fallback.2, after);
        }
        let tree = normalize_symbols(raw_tree, pending.language);
        let symbols = tree.as_array().unwrap_or(&[]);
        if pending.place.is_none() {
            let Some((first, last)) = narrowest_at(
                symbols,
                &source,
                pending.language,
                &pending.encoding,
                pending.expected_anchor,
            ) else {
                return (fallback.0, fallback.1, fallback.2, after);
            };
            return (first, last, span_of(&source, first, last), after);
        }
        let Some(place) = pending.place else {
            return (fallback.0, fallback.1, fallback.2, after);
        };
        let Some((first, last)) = locate_anchor(
            symbols,
            &pending.name,
            &pending.name_path,
            &source,
            pending.language,
            &pending.encoding,
            pending.expected_anchor,
        ) else {
            return (fallback.0, fallback.1, fallback.2, after);
        };
        let Some((start, end)) =
            crate::edit::inserted_lines_beside(&source, first, last, place, pending.composed.count)
        else {
            return (fallback.0, fallback.1, fallback.2, after);
        };
        (start, end, span_of(&source, start, end), after)
    }
    fn remember_file(&self, path: &Path, bodies: &[String]) {
        let pairs: Vec<_> = bodies
            .iter()
            .map(|body| (path.to_path_buf(), body.clone()))
            .collect();
        self.remember_bodies(&pairs);
    }
    fn remember_bodies(&self, bodies: &[(PathBuf, String)]) {
        if bodies.is_empty() {
            return;
        }
        let mut seen = lock(&self.seen);
        for (path, body) in bodies {
            let Ok(path) = canonical(path) else {
                continue;
            };
            seen.note(&path, body);
        }
    }
    pub fn stop(&self) {
        self.shared.stop();
    }
}

const SEEN_LIMIT: usize = 4096;

#[derive(Default)]
struct SeenSet {
    hashes: HashSet<u64>,
}
impl SeenSet {
    fn note(&mut self, path: &Path, symbol: &str) {
        self.add(seen_hash(path, symbol));
    }
    fn add(&mut self, hash: u64) {
        if self.hashes.len() >= SEEN_LIMIT && !self.hashes.contains(&hash) {
            // ponytail: at 4096 the set is cleared instead of dropping one entry
            self.hashes.clear();
        }
        self.hashes.insert(hash);
    }
    fn contains_symbol(&self, path: &Path, symbol: &str) -> bool {
        self.hashes.contains(&seen_hash(path, symbol))
    }
}

fn seen_hash(path: &Path, symbol: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    path.to_string_lossy().hash(&mut hasher);
    symbol.hash(&mut hasher);
    hasher.finish()
}

fn unseen_message(name_path: &str, path: &str, first: u64, last: u64, symbol: &str) -> String {
    let mut out = format!(
        "not replaced: this session has not read {name_path} as it is now. Its current text, {path} {first}-{last}:\n<<<\n"
    );
    for row in crate::edit::line_contents(symbol) {
        out.push_str(&row);
        out.push('\n');
    }
    out.push_str(">>>\nCall replace_symbol again to replace it.");
    out
}

fn require_seen(
    set: &mut SeenSet,
    path: &Path,
    name_path: &str,
    file: &str,
    first: u64,
    last: u64,
    symbol: &str,
) -> Result<(), String> {
    if set.contains_symbol(path, symbol) {
        return Ok(());
    }
    set.note(path, symbol);
    Err(unseen_message(name_path, file, first, last, symbol))
}

/// Moves the session's "already read" state from a renamed file's old path to its new
/// one: every symbol of the file's tree that was read in the old text (the edits of a
/// rename move no line) counts as read at the new path, so `replace_symbol` works there
/// without another read. Returns how many were moved.
#[allow(clippy::too_many_arguments)]
fn move_seen(
    seen: &Mutex<SeenSet>,
    from: &Path,
    to: &Path,
    old_text: &str,
    new_text: &str,
    tree: &[Value],
    language: Lang,
    encoding: &str,
) -> usize {
    let mut moved = 0;
    let mut seen = lock(seen);
    each_symbol(tree, &mut |symbol| {
        let Some((first, last)) = symbol_bounds(symbol, new_text, language, encoding) else {
            return;
        };
        let (Some(old_span), Some(new_span)) = (
            crate::edit::line_span(old_text, first, last),
            crate::edit::line_span(new_text, first, last),
        ) else {
            return;
        };
        if seen.contains_symbol(from, old_span) {
            seen.note(to, new_span);
            // The old path is gone; it keeps nothing.
            seen.hashes.remove(&seen_hash(from, old_span));
            moved += 1;
        }
    });
    moved
}

/// The end of a refusal that put files back: what is as it was, and what is not.
fn restore_note(restored: &[String], failed: &[String]) -> String {
    let mut note = String::new();
    if !restored.is_empty() {
        note.push_str(&format!("; restored: {}", restored.join(", ")));
    }
    if !failed.is_empty() {
        note.push_str(&format!("; could not restore: {}", failed.join(", ")));
    }
    note
}
/// Puts back what a rename wrote before it failed: the file of a class-like its name
/// first, then the texts in reverse order. What could not be put back is named.
fn undo_rename(
    files: &[RenameFile],
    written: &[usize],
    moved: Option<&FileMove>,
) -> (Vec<String>, Vec<String>) {
    let mut restored = Vec::new();
    let mut failed = Vec::new();
    let name_back = moved.is_none_or(|m| crate::edit::move_file(&m.to, &m.from).is_ok());
    if let Some(moved) = moved
        && !name_back
    {
        failed.push(format!("{} (still at {})", moved.from_rel, moved.to_rel));
    }
    for &i in written.iter().rev() {
        let previous = &files[i];
        // A file whose name could not be put back keeps its new text where it is.
        if !name_back && moved.is_some_and(|m| m.from == previous.file) {
            continue;
        }
        let rel = match moved {
            Some(moved) if moved.from == previous.file => moved.from_rel.clone(),
            _ => previous.rel.clone(),
        };
        let result = crate::edit::fingerprint(&previous.file).and_then(|fp| {
            crate::edit::write_atomic(&previous.file, previous.bom, &previous.text, &fp)
                .map_err(|e| format!("{e:?}"))
        });
        if result.is_ok() {
            restored.push(rel);
        } else {
            failed.push(rel);
        }
    }
    (restored, failed)
}

#[derive(Debug)]
struct WriteInput {
    name: String,
    raw: String,
    text: String,
    line: Option<u64>,
    place: Option<crate::edit::Place>,
}

fn parse_write(args: Option<&Value>, inserting: bool) -> Result<WriteInput, String> {
    let name = args
        .and_then(|v| v.str_at("name"))
        .ok_or("name must be a string")?;
    let raw = args
        .and_then(|v| v.str_at("path"))
        .ok_or("path must be a string")?;
    let text = args
        .and_then(|v| v.str_at("text"))
        .ok_or("text must be a string")?;
    if text.chars().all(char::is_whitespace) {
        return Err("text must not be empty".into());
    }
    let line = if args.and_then(|v| v.get("line")).is_some() {
        Some(positive_arg(args, "line", 1)? as u64)
    } else {
        None
    };
    let place = if inserting {
        Some(match args.and_then(|v| v.str_at("where")) {
            Some("before") => crate::edit::Place::Before,
            Some("after") => crate::edit::Place::After,
            _ => return Err("where must be \"before\" or \"after\"".into()),
        })
    } else {
        None
    };
    Ok(WriteInput {
        name: name.to_string(),
        raw: raw.to_string(),
        text: text.to_string(),
        line,
        place,
    })
}

struct Pending {
    client: Arc<Client>,
    file: PathBuf,
    raw: String,
    language: Lang,
    encoding: String,
    name: String,
    name_path: String,
    old_first: usize,
    old_last: usize,
    expected_anchor: usize,
    composed: crate::edit::Composed,
    place: Option<crate::edit::Place>,
    deadline: Instant,
    before: Option<Vec<Value>>,
}

/// What the servers were told of an edit, and what they had said before.
struct Written {
    source: String,
    pushes_before: u64,
    /// When the text was given to the server; what it says of the file from then on is
    /// of that text.
    sent_at: Instant,
    /// Whether the text was new to the server; `None` if it is gone.
    sent: Option<bool>,
    symbol_client: Option<Arc<Client>>,
}

struct Attempt {
    pending: Pending,
    fingerprint: crate::edit::Fingerprint,
    bom: bool,
}

fn finish_line(pending: &Pending, first: usize, last: usize) -> String {
    if first == pending.composed.new_first && last == pending.composed.new_last {
        return pending.composed.line.clone();
    }
    match pending.place {
        None => crate::edit::replace_message(
            &pending.name_path,
            &pending.raw,
            pending.old_first,
            pending.old_last,
            first,
            last,
            pending.composed.as_given,
        ),
        Some(place) => crate::edit::insert_message(
            &pending.name_path,
            &pending.raw,
            pending.composed.count,
            place,
            first,
            last,
        ),
    }
}

fn ensure_hierarchical(tree: &Value, path: &str) -> Result<(), String> {
    match tree {
        Value::Null => Ok(()),
        Value::Arr(items)
            if items
                .iter()
                .all(|item| item.get("selectionRange").is_some()) =>
        {
            Ok(())
        }
        _ => Err(format!(
            "this language server gives no editable ranges for {path}"
        )),
    }
}

fn span_of(text: &str, first: usize, last: usize) -> String {
    crate::edit::line_span(text, first, last)
        .unwrap_or("")
        .to_string()
}

fn each_symbol<'a>(symbols: &'a [Value], visit: &mut dyn FnMut(&'a Value)) {
    fn walk<'a>(symbols: &'a [Value], visit: &mut dyn FnMut(&'a Value)) {
        for symbol in symbols {
            visit(symbol);
            if let Some(children) = symbol.get("children").and_then(Value::as_array) {
                walk(children, visit);
            }
        }
    }
    walk(symbols, visit);
}

fn symbol_bounds(
    symbol: &Value,
    text: &str,
    language: Lang,
    encoding: &str,
) -> Option<(usize, usize)> {
    let name = symbol.str_at("name")?;
    let range = symbol.get("range").and_then(lsp_range)?;
    let selection = symbol.get("selectionRange").and_then(lsp_range)?;
    crate::edit::symbol_text(text, language, encoding, range, selection, name).ok()
}

fn narrowest_at(
    symbols: &[Value],
    text: &str,
    language: Lang,
    encoding: &str,
    anchor: usize,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    each_symbol(symbols, &mut |symbol| {
        let Some((first, last)) = symbol_bounds(symbol, text, language, encoding) else {
            return;
        };
        if first != anchor {
            return;
        }
        let narrower = best.is_none_or(|(_, old_last)| {
            last.saturating_sub(first) < old_last.saturating_sub(anchor)
        });
        if narrower {
            best = Some((first, last));
        }
    });
    best
}

fn locate_anchor(
    symbols: &[Value],
    name: &str,
    name_path: &str,
    text: &str,
    language: Lang,
    encoding: &str,
    expected_first: usize,
) -> Option<(usize, usize)> {
    let mut found = Vec::new();
    find_in_tree(
        symbols,
        &mut Vec::new(),
        name,
        false,
        None,
        &mut found,
        language,
        encoding,
    );
    let exact = found.iter().any(|item| item.path == name_path);
    let mut best: Option<(usize, usize)> = None;
    for item in &found {
        if exact && item.path != name_path {
            continue;
        }
        let Some(span) = &item.span else {
            continue;
        };
        let Ok((first, last)) = crate::edit::symbol_text(
            text,
            language,
            encoding,
            span.range,
            span.selection,
            &item.own_name,
        ) else {
            continue;
        };
        if first != expected_first {
            continue;
        }
        let narrower = best.is_none_or(|(_, old_last)| {
            last.saturating_sub(first) < old_last.saturating_sub(expected_first)
        });
        if narrower {
            best = Some((first, last));
        }
    }
    best
}

const FILTER_KINDS: [&str; 10] = [
    "function",
    "method",
    "class",
    "struct",
    "enum",
    "interface",
    "constant",
    "variable",
    "field",
    "module",
];
fn file_language(file: &Path) -> Result<Lang, String> {
    Lang::from_path(file).ok_or_else(|| {
        format!(
            "no language server is configured for .{} files",
            file.extension().and_then(|e| e.to_str()).unwrap_or("")
        )
    })
}
/// Folders that hold dependencies or output, never the project's own sources.
const SKIP_DIRS: [&str; 9] = [
    ".git",
    "node_modules",
    "target",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
];
/// Whether a folder is left out: one of those, a Python environment under any name, or the
/// `var` and `cache` a PHP framework writes beside composer.json (elsewhere those names are
/// a project's own: Go's `internal/cache`).
pub(crate) fn skipped_dir(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    SKIP_DIRS.contains(&name.as_ref())
        || path.join("pyvenv.cfg").is_file()
        || matches!(name.as_ref(), "var" | "cache")
            && path.with_file_name("composer.json").is_file()
}
fn scan_sources(dir: &Path, language: Lang) -> Vec<PathBuf> {
    fn visit(dir: &Path, language: Lang, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() && Lang::from_path(&path) == Some(language) {
                out.push(path);
            } else if kind.is_dir() && depth < 3 && !skipped_dir(&path) {
                visit(&path, language, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    visit(dir, language, 1, &mut out);
    out.sort();
    out
}
/// The line a rename ends with, for every language: what the scan for the old name found
/// below the project root. The server renames what it resolved; a mention in a comment or a
/// string stays, and so does a use it did not see. Said, never claimed complete. With
/// `listed_apart` some lines were listed on their own above (possible uses, a file name).
fn format_leftovers(language: Lang, leftovers: &[(String, u64)], listed_apart: bool) -> String {
    if leftovers.is_empty() {
        return if listed_apart {
            "no other line that was searched still holds the old name as a whole word".to_owned()
        } else {
            "no line that was searched still holds the old name as a whole word".to_owned()
        };
    }
    let scope = if language == Lang::Php {
        "comments, strings, YAML/XML/Twig/Neon configuration, or uses the server did not see"
    } else {
        "comments, strings, or uses the server did not see"
    };
    let mut list = leftovers
        .iter()
        .take(10)
        .map(|(path, line)| format!("{path}:{line}"))
        .collect::<Vec<_>>()
        .join(" · ");
    if leftovers.len() > 10 {
        list.push_str(&format!(" · and {} more", leftovers.len() - 10));
    }
    format!(
        "old name still in {} lines ({scope}): {list}",
        leftovers.len()
    )
}
/// What the scan did not search, said with its result: the old name may still be there.
fn format_unread(unread: &[String]) -> Option<String> {
    let first = unread.iter().take(8).cloned().collect::<Vec<_>>();
    let more = match unread.len() - first.len() {
        0 => String::new(),
        n => format!(" · and {n} more"),
    };
    (!first.is_empty()).then(|| format!("not searched: {}{more}", first.join(" · ")))
}
/// The possible uses of a renamed PHP member that stay, first in the answer: up to
/// `USES_LISTED` `file:line` with the line, then the count of the rest.
fn format_possible_uses(uses: &[(String, u64, String)]) -> String {
    let mut out = format!(
        "possible uses left, the type is unknown ({} {}, not edited):",
        uses.len(),
        if uses.len() == 1 { "line" } else { "lines" }
    );
    for (path, line, text) in uses.iter().take(USES_LISTED) {
        out.push_str(&format!("\n  {path}:{line}  {text}"));
    }
    if uses.len() > USES_LISTED {
        out.push_str(&format!("\n  and {} more", uses.len() - USES_LISTED));
    }
    out
}
/// The lines that still hold a renamed PHP file's old name as text, before the other
/// remaining names.
fn format_file_lines(file_name: &str, lines: &[(String, u64)]) -> String {
    let mut list = lines
        .iter()
        .take(10)
        .map(|(path, line)| format!("{path}:{line}"))
        .collect::<Vec<_>>()
        .join(" · ");
    if lines.len() > 10 {
        list.push_str(&format!(" · and {} more", lines.len() - 10));
    }
    format!(
        "{file_name} is still written in {} {} (require, include, classmap, YAML, XML; not changed): {list}",
        lines.len(),
        if lines.len() == 1 { "line" } else { "lines" }
    )
}
/// What the scan after a rename found below the project root (§3.7 step 9).
struct Scan {
    /// Lines that hold the old name as a whole word, other than the ones listed apart.
    leftovers: Vec<(String, u64)>,
    /// PHP: uses of the old member name that were not edited, the type unknown.
    uses: Vec<UseSite>,
    /// PHP: lines that hold the old file name of a renamed class-like as text.
    file_lines: Vec<(String, u64)>,
    /// What was not searched: folders left out, links, files that cannot be read.
    unread: Vec<String>,
}
/// A line that may use a renamed PHP method, property or constant: `->old(`, `::old`,
/// `'old'` in a callable.
struct UseSite {
    path: PathBuf,
    rel: String,
    line: u64,
    /// The line, trimmed.
    text: String,
    /// Byte offsets of the name's uses on the line, in the file's text.
    bytes: Vec<usize>,
}
/// At most this many possible uses are asked of the server, within this time.
const USES_ASKED: usize = 120;
const USES_BUDGET: Duration = Duration::from_secs(4);
const USES_LISTED: usize = 20;

/// Lines of the project's files that hold `name` as a whole word: what a rename left
/// behind (comments, strings, uses the server did not see). Every file is read, so this is
/// not bounded the way the server's answer is. For PHP the templates and configuration
/// files a name may be written in are read too, without case, as PHP itself spells names.
#[cfg(test)]
fn leftover_lines(root: &Path, language: Lang, name: &str) -> Vec<(String, u64)> {
    let mut out = scan_names(root, language, name, None, None).leftovers;
    out.sort();
    out
}
/// The scan after a rename: the lines with the old name, and for PHP the uses of a
/// renamed member the server may have missed (`member`: `kind`'s name) and the lines that
/// hold the old file name of a renamed class-like (`file_name`). A possible use is not
/// counted among the other remaining names: it is listed apart, and so is a file name.
fn scan_names(
    root: &Path,
    language: Lang,
    name: &str,
    member: Option<&str>,
    file_name: Option<&str>,
) -> Scan {
    fn extension(path: &Path) -> String {
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    }
    fn visit(
        dir: &Path,
        root: &Path,
        language: Lang,
        name: &str,
        member: Option<&str>,
        file_name: Option<&str>,
        scan: &mut Scan,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            scan.unread
                .push(format!("{}/ (not readable)", relative(root, dir)));
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                let names = scanned_for_names(&path, language);
                let file_name_here = file_name.is_some_and(|_| {
                    names || crate::php::FILE_NAME_EXTENSIONS.contains(&extension(&path).as_str())
                });
                if !(names || file_name_here) {
                    continue;
                }
                // A regular file below the root, at most 8 MB (tools::project_text).
                let rel = relative(root, &path);
                let Ok(text) = project_text(root, &path) else {
                    scan.unread
                        .push(format!("{rel} (not UTF-8, too large or not readable)"));
                    continue;
                };
                let member = member.filter(|_| Lang::from_path(&path) == Some(Lang::Php));
                let mut start = 0;
                for (n, line) in text.split_inclusive('\n').enumerate() {
                    let line_number = n as u64 + 1;
                    let content = line.trim_end_matches(['\r', '\n']);
                    let uses = member
                        .filter(|_| !crate::php::comment_line(content))
                        .map(|member| crate::php::possible_uses(content, name, member))
                        .unwrap_or_default();
                    let file_line = file_name_here
                        && file_name.is_some_and(|f| crate::php::holds_file_name(content, f));
                    let indent = content.len() - content.trim_start().len();
                    if let Some(first) = uses.first() {
                        scan.uses.push(UseSite {
                            path: path.clone(),
                            rel: rel.clone(),
                            line: line_number,
                            text: shortened(content.trim(), first - indent),
                            bytes: uses.iter().map(|at| start + at).collect(),
                        });
                    }
                    if uses.is_empty()
                        && !file_line
                        && names
                        && has_word(content, name, language == Lang::Php)
                    {
                        scan.leftovers.push((rel.clone(), line_number));
                    }
                    if file_line {
                        scan.file_lines.push((rel.clone(), line_number));
                    }
                    start += line.len();
                }
            } else if kind.is_dir() {
                if !skipped_dir(&path) {
                    visit(&path, root, language, name, member, file_name, scan);
                } else if entry.file_name() != ".git" {
                    scan.unread.push(format!("{}/", relative(root, &path)));
                }
            } else if kind.is_symlink()
                && (scanned_for_names(&path, language)
                    || std::fs::metadata(&path).is_ok_and(|m| m.is_dir()))
            {
                scan.unread
                    .push(format!("{} (link)", relative(root, &path)));
            }
        }
    }
    let mut scan = Scan {
        leftovers: Vec::new(),
        uses: Vec::new(),
        file_lines: Vec::new(),
        unread: Vec::new(),
    };
    visit(root, root, language, name, member, file_name, &mut scan);
    scan.leftovers.sort();
    scan.file_lines.sort();
    scan.unread.sort();
    scan
}

/// At most 200 characters of `line` around byte `at`: a minified file is one line.
fn shortened(line: &str, at: usize) -> String {
    if line.chars().nth(200).is_none() {
        return line.to_owned();
    }
    let before = line[..at].chars().rev().take(80).map(char::len_utf8);
    let start = at - before.sum::<usize>();
    let text: String = line[start..].chars().take(200).collect();
    let cut = start + text.len() < line.len();
    format!(
        "{}{text}{}",
        if start > 0 { "…" } else { "" },
        if cut { "…" } else { "" }
    )
}
/// The possible uses that stay in the answer: `textDocument/definition` at each name;
/// one the server resolves is a use of another class's member and is left out, unless it
/// resolves to the renamed symbol itself (a use the references missed). Bounded by
/// `USES_ASKED` and `USES_BUDGET`; the ones not asked about are listed.
#[allow(clippy::too_many_arguments)]
fn resolved_uses(
    client: &Arc<Client>,
    root: &Path,
    uses: &[UseSite],
    declaring: &Path,
    serving: &impl Fn(&Path) -> PathBuf,
    selection: Option<crate::edit::Range>,
    encoding: &str,
    deadline: Instant,
) -> Vec<(String, u64, String)> {
    let end = (Instant::now() + USES_BUDGET).min(deadline);
    let mut texts: HashMap<PathBuf, String> = HashMap::new();
    let mut out = Vec::new();
    let mut asked = 0;
    for site in uses {
        let left = |out: &mut Vec<(String, u64, String)>| {
            out.push((site.rel.clone(), site.line, site.text.clone()))
        };
        if Instant::now() >= end || asked >= USES_ASKED {
            left(&mut out);
            continue;
        }
        let text = match texts.entry(site.path.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(project_text(root, &site.path).unwrap_or_default())
            }
        };
        if client.open(&site.path, text).is_err() {
            left(&mut out);
            continue;
        }
        // Of several uses on one line, the line is said once, at the first that is left.
        for byte in &site.bytes {
            let position = crate::edit::byte_position(text, *byte, encoding);
            let Some(position) = position.filter(|_| Instant::now() < end && asked < USES_ASKED)
            else {
                left(&mut out);
                break;
            };
            asked += 1;
            let params = crate::lsp::obj(vec![
                (
                    "textDocument",
                    crate::lsp::obj(vec![("uri", crate::lsp::s(&crate::lsp::uri(&site.path)))]),
                ),
                (
                    "position",
                    crate::lsp::obj(vec![
                        ("line", Value::Num(position.line as f64)),
                        ("character", Value::Num(position.character as f64)),
                    ]),
                ),
            ]);
            let result = client
                .request(
                    "textDocument/definition",
                    params,
                    end.saturating_duration_since(Instant::now()),
                )
                .unwrap_or(Value::Null);
            let resolved = definition_locations(&result);
            let to_renamed = resolved.iter().any(|(path, range)| {
                serving(declaring) == *path
                    && selection.is_some_and(|s| {
                        s.start.line <= range.start.line && range.start.line <= s.end.line
                    })
            });
            if resolved.is_empty() || to_renamed {
                left(&mut out);
                break;
            }
        }
    }
    out
}

/// What `textDocument/definition` answered: a location, a list of them, or links.
fn definition_locations(result: &Value) -> Vec<(PathBuf, crate::edit::Range)> {
    let mut out = php_locations(result);
    if out.is_empty()
        && let Some(items) = result.as_array()
    {
        for item in items {
            if let (Some(uri), Some(range)) = (
                item.str_at("targetUri"),
                item.get("targetSelectionRange").and_then(lsp_range),
            ) && let Some(path) = crate::lsp::decode_file_uri(uri)
            {
                out.push((canonical(&path).unwrap_or(path), range));
            }
        }
    }
    out
}
/// Whether the scan for an old name reads `path`: a file of `language`, and for PHP a
/// template or configuration file as well (§3.7).
fn scanned_for_names(path: &Path, language: Lang) -> bool {
    if Lang::from_path(path) == Some(language) {
        return true;
    }
    // A component that uses a module, with or without a server that could read it.
    if matches!(language, Lang::TypeScript | Lang::Vue)
        && (Lang::from_path(path).is_some_and(|l| matches!(l, Lang::TypeScript | Lang::Vue))
            || path
                .extension()
                .is_some_and(|e| e == "svelte" || e == "astro"))
    {
        return true;
    }
    language == Lang::Php
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| crate::php::SCAN_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}
/// Whether `line` holds `name` as a whole word (letters, digits and `_` around it).
fn has_word(line: &str, name: &str, fold_case: bool) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let (line, name) = if fold_case {
        (line.to_ascii_lowercase(), name.to_ascii_lowercase())
    } else {
        (line.to_owned(), name.to_owned())
    };
    let mut rest = line.as_str();
    while let Some(at) = rest.find(name.as_str()) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + name.len()..].chars().next();
        if !before.is_some_and(word) && !after.is_some_and(word) {
            return true;
        }
        rest = &rest[at + name.len()..];
    }
    false
}
fn normalize_symbols(mut tree: Value, language: Lang) -> Value {
    fn visit(items: &mut Vec<Value>, language: Lang, top: bool) {
        if matches!(language, Lang::TypeScript | Lang::Vue) {
            items.sort_by_key(|v| {
                let start = v.get("range").and_then(|r| r.get("start"));
                (
                    number(start.and_then(|s| s.get("line"))),
                    number(start.and_then(|s| s.get("character"))),
                )
            });
        }
        for item in items {
            let parent_kind = number(item.get("kind"));
            let parent_name = item.str_at("name").unwrap_or("").to_owned();
            if let Value::Obj(fields) = item {
                if top
                    && language == Lang::Go
                    && let Some((_, Value::Str(name))) =
                        fields.iter_mut().find(|(k, _)| k == "name")
                    && let Some((receiver, method)) =
                        name.strip_prefix('(').and_then(|n| n.split_once(")."))
                {
                    let receiver = receiver
                        .trim_start_matches('*')
                        .split('[')
                        .next()
                        .unwrap_or("");
                    if !receiver.is_empty() && !method.is_empty() {
                        *name = format!("{receiver}/{method}");
                    }
                }
                // clangd names a method defined outside its class `Class::method`.
                if language == Lang::Cpp
                    && let Some((_, Value::Str(name))) =
                        fields.iter_mut().find(|(k, _)| k == "name")
                    && name.contains("::")
                {
                    *name = name.replace("::", "/");
                }
                if let Some((_, Value::Arr(children))) =
                    fields.iter_mut().find(|(k, _)| k == "children")
                {
                    // kotlin-lsp and the Dart server list the unnamed constructor under its
                    // own class, named like it; the class alone answers to that name.
                    if matches!(language, Lang::Kotlin | Lang::Dart) {
                        children.retain(|c| {
                            number(c.get("kind")) != 9
                                || c.str_at("name") != Some(parent_name.as_str())
                        });
                    }
                    if language == Lang::Python && matches!(parent_kind, 6 | 9 | 12) {
                        children.retain(|c| number(c.get("kind")) != 13);
                    }
                    visit(children, language, false);
                }
            }
        }
    }
    if let Value::Arr(items) = &mut tree {
        visit(items, language, true);
    }
    tree
}
#[allow(clippy::too_many_arguments)]
fn format_directory_trees(
    root: &Path,
    trees: &BTreeMap<PathBuf, Option<(Value, String, String)>>,
    name: &str,
    substring: bool,
    filter: Option<&str>,
    max: usize,
    body: bool,
    limited: bool,
) -> (String, Vec<(PathBuf, String)>) {
    let mut matches = Vec::new();
    let mut skipped = 0;
    for (path, entry) in trees {
        let Some((tree, text, encoding)) = entry else {
            skipped += 1;
            continue;
        };
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap_or(&[]),
            &mut Vec::new(),
            name,
            substring,
            filter,
            &mut found,
            Lang::from_path(path).unwrap_or(Lang::Rust),
            encoding,
        );
        for item in found {
            matches.push((path.clone(), relative(root, path), text, item));
        }
    }
    matches.sort_by(|a, b| a.1.cmp(&b.1));
    let mut lines = vec![format!(
        "{} {}",
        matches.len(),
        if matches.len() == 1 {
            "match"
        } else {
            "matches"
        }
    )];
    let mut seen = Vec::new();
    for (absolute, path, text, item) in matches.iter().take(max) {
        let (formatted, bodies) = render_found(path, text, std::slice::from_ref(item), 1, body);
        lines.extend(formatted.lines().skip(1).map(str::to_owned));
        for body_text in bodies {
            seen.push((absolute.clone(), body_text));
        }
    }
    if matches.len() > max {
        lines.push(format!(
            "… {} more matches not shown; narrow with path or kind",
            matches.len() - max
        ));
    }
    if skipped > 0 {
        lines.push(format!("{skipped} files could not be read from the server"));
    }
    if limited {
        lines.push("the server's limit was reached; narrow with path".into());
    }
    (lines.join("\n"), seen)
}
fn workspace_files(
    root: &Path,
    directory: &Path,
    workspace: &Value,
    language: Lang,
) -> BTreeMap<String, PathBuf> {
    let mut files = BTreeMap::new();
    for symbol in workspace.as_array().unwrap_or(&[]) {
        let Some(path) = symbol
            .get("location")
            .and_then(|l| l.str_at("uri"))
            .and_then(crate::lsp::decode_file_uri)
        else {
            continue;
        };
        if Lang::from_path(&path) != Some(language) || inside_root(directory, &path).is_none() {
            continue;
        }
        if let Some(rel) = inside_root(root, &path) {
            files.insert(rel, path);
        }
    }
    files
}
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn format_directory(
    root: &Path,
    directory: &Path,
    workspace: &Value,
    trees: &BTreeMap<PathBuf, Option<(Value, String, String)>>,
    name: &str,
    substring: bool,
    filter: Option<&str>,
    max: usize,
    body: bool,
) -> String {
    let mut matches = Vec::new();
    let mut skipped = 0;
    for (rel, path) in workspace_files(root, directory, workspace, Lang::Rust) {
        let Some(Some((tree, text, encoding))) = trees.get(&path) else {
            skipped += 1;
            continue;
        };
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap_or(&[]),
            &mut Vec::new(),
            name,
            substring,
            filter,
            &mut found,
            Lang::Rust,
            encoding,
        );
        for item in found {
            matches.push((rel.clone(), text, item));
        }
    }
    let mut lines = vec![format!(
        "{} {}",
        matches.len(),
        if matches.len() == 1 {
            "match"
        } else {
            "matches"
        }
    )];
    for (path, text, item) in matches.iter().take(max) {
        let formatted = format_found(path, text, std::slice::from_ref(item), 1, body);
        lines.extend(formatted.lines().skip(1).map(str::to_owned));
    }
    if matches.len() > max {
        lines.push(format!(
            "… {} more matches not shown; narrow with path or kind",
            matches.len() - max
        ));
    }
    if skipped > 0 {
        lines.push(format!("{skipped} files could not be read from the server"));
    }
    if workspace.as_array().is_some_and(|a| a.len() == 128) {
        lines.push("the server's limit was reached; narrow with path".into());
    }
    lines.join("\n")
}

fn character_column(line: &str, position: u64, encoding: &str) -> usize {
    let mut units = 0u64;
    let mut count = 0usize;
    for c in line.chars() {
        let width = if encoding == "utf-8" {
            c.len_utf8()
        } else {
            c.len_utf16()
        } as u64;
        if units.saturating_add(width) > position {
            break;
        }
        units += width;
        count += 1;
    }
    count + 1
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PullAttempt {
    Full,
    MethodNotFound,
    Failed,
    Timeout,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiagChoice {
    UsePull,
    WaitForPush,
    UseStored,
    NotReady,
}
fn choose_diagnostics(
    pull: PullAttempt,
    text_sent: bool,
    counter_before: u64,
    counter_after: u64,
    wait_expired: bool,
) -> DiagChoice {
    if pull == PullAttempt::Full {
        return DiagChoice::UsePull;
    }
    if !text_sent {
        return DiagChoice::UseStored;
    }
    if counter_after > counter_before {
        return DiagChoice::UseStored;
    }
    if wait_expired {
        DiagChoice::NotReady
    } else {
        DiagChoice::WaitForPush
    }
}
fn classify_pull(result: &Result<Value, Error>) -> PullAttempt {
    match result {
        Ok(report)
            if report.str_at("kind") == Some("full")
                && report.get("items").and_then(Value::as_array).is_some() =>
        {
            PullAttempt::Full
        }
        Err(Error::Rpc(-32601, _)) => PullAttempt::MethodNotFound,
        Err(Error::Timeout) => PullAttempt::Timeout,
        _ => PullAttempt::Failed,
    }
}
fn push_count(client: &Client, file: &Path) -> u64 {
    lock(&client.state)
        .diagnostic_pushes
        .get(file)
        .copied()
        .unwrap_or(0)
}
fn push_snapshot(client: &Client, file: &Path) -> (u64, Vec<Value>) {
    let state = lock(&client.state);
    (
        state.diagnostic_pushes.get(file).copied().unwrap_or(0),
        state.diagnostics.get(file).cloned().unwrap_or_default(),
    )
}
/// Whether an analysis run that began after `since` has ended on the Dart server, which
/// publishes only the files whose diagnostics changed and so may say nothing at all.
fn analysis_ended_since(client: &Client, since: Instant, deadline: Instant) -> bool {
    loop {
        {
            let st = lock(&client.state);
            let active = st.indexing || st.progress_tokens.contains("ANALYZING");
            if !active
                && st.index_began.is_some_and(|b| b >= since)
                && st.index_ended.is_some_and(|e| e >= since)
            {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
/// The diagnostics of `file` after its text was sent (`text_sent`), or the ones the server
/// holds (otherwise).
fn current_diagnostics(
    client: &Client,
    file: &Path,
    language: Lang,
    text_sent: bool,
    pushes_before: u64,
    sent_at: Instant,
    deadline: Instant,
) -> Option<Vec<Value>> {
    let (limit, quiet) = match language {
        Lang::Rust => (Duration::from_secs(4), Duration::ZERO),
        Lang::Python => (Duration::from_secs(3), Duration::from_millis(300)),
        Lang::Go => (Duration::from_secs(2), Duration::from_millis(300)),
        // clangd rebuilds the headers of a file before its final push: seconds on a big project.
        Lang::Cpp => (Duration::from_secs(20), Duration::from_millis(500)),
        Lang::Kotlin | Lang::Swift => (Duration::from_secs(5), Duration::ZERO),
        // The analysis server re-reads what the change touches before it publishes.
        Lang::Dart => (Duration::from_secs(8), Duration::ZERO),
        // Intelephense diagnoses at once when told of a save (intelephense_diagnostics).
        Lang::Php => (Duration::from_secs(6), Duration::ZERO),
        _ => (Duration::from_secs(3), Duration::from_secs(1)),
    };
    let end = (Instant::now() + limit).min(deadline);
    if language == Lang::Php {
        // A document whose text was sent is diagnosed by the save the caller told of
        // (intelephense_diagnostics); one whose text was not sent holds its last diagnosis,
        // if that is for the text tocapu sent last.
        if !text_sent {
            return intelephense_stored(client, file);
        }
        return intelephense_diagnostics(client, file, end);
    }
    if language == Lang::Dart && text_sent {
        // See analysis_ended_since: the run that saw the text is the answer, pushed or not.
        return analysis_ended_since(client, sent_at, end).then(|| push_snapshot(client, file).1);
    }
    if matches!(
        language,
        Lang::Rust | Lang::Python | Lang::Kotlin | Lang::Swift
    ) {
        let result = pull_diagnostic(client, file, end);
        match classify_pull(&result) {
            PullAttempt::Full => {
                return result.ok()?.get("items")?.as_array().map(<[Value]>::to_vec);
            }
            PullAttempt::MethodNotFound if language == Lang::Python => {}
            _ => return None,
        }
    }
    if matches!(language, Lang::TypeScript | Lang::Vue)
        && let Some(items) = tsserver_diagnostics(client, file, end)
    {
        return Some(items);
    }
    if matches!(language, Lang::Go | Lang::Cpp) {
        // gopls names the version each push is for; pushes for older versions arrive late.
        let sent = client.version(file)?;
        // clangd pushes once from the old headers, goes idle, and pushes again 70 ms later
        // (measured): its answer counts once it has stood for half a second.
        let hold = if language == Lang::Cpp {
            quiet
        } else {
            Duration::ZERO
        };
        let mut stable: Option<(u64, Instant)> = None;
        loop {
            let state = lock(&client.state);
            let pushes = state.diagnostic_pushes.get(file).copied().unwrap_or(0);
            if state
                .diagnostic_versions
                .get(file)
                .is_some_and(|v| *v >= sent)
                && !state.busy_files.contains(file)
            {
                match stable {
                    Some((n, since)) if n == pushes && since.elapsed() >= hold => {
                        return Some(state.diagnostics.get(file).cloned().unwrap_or_default());
                    }
                    Some((n, _)) if n == pushes => {}
                    _ => stable = Some((pushes, Instant::now())),
                }
                if hold.is_zero() {
                    return Some(state.diagnostics.get(file).cloned().unwrap_or_default());
                }
            } else {
                stable = None;
            }
            drop(state);
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if !text_sent {
        return Some(push_snapshot(client, file).1);
    }
    let mut last = pushes_before;
    let mut changed_at = None;
    loop {
        let (count, stored) = push_snapshot(client, file);
        let now = Instant::now();
        if count > last {
            last = count;
            // Intelephense clears a file's diagnostics 20 ms after it is opened and publishes
            // the real ones a second later (measured): the reset is not an answer.
            let reset = language == Lang::Php
                && stored.is_empty()
                && now.duration_since(sent_at) < Duration::from_millis(500);
            if !reset {
                changed_at = Some(now);
            }
        }
        if changed_at.is_some_and(|t| now.duration_since(t) >= quiet) {
            return Some(stored);
        }
        if now >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50).min(end.saturating_duration_since(now)));
    }
}
/// Intelephense after tocapu told of a save (`Client::saved`, which follows the texts it
/// sends and `Client::take_symbols`): the document's push comes at once, 7 to 90 ms
/// (measured on 1.14.4), and every other open document's right after it. A push counts
/// only when it is current (`intelephense_stored`): one made before a text was sent or a
/// symbol re-read followed resolved names against the earlier texts. The server also
/// diagnoses the open documents when an index run ends (its `indexingEnded`), which can
/// fall before the save is told of (measured: a cold rename waited half its budget for a
/// push that had come): such a current push is the same answer. Before this every file's
/// own push was awaited 1 s after its didChange (Intelephense's default,
/// DIAGNOSE_DEBOUNCE_WAIT), and earlier still a quiet second push per file.
fn intelephense_diagnostics(client: &Client, file: &Path, end: Instant) -> Option<Vec<Value>> {
    loop {
        if let Some(items) = intelephense_stored(client, file) {
            return Some(items);
        }
        let now = Instant::now();
        if now >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10).min(end.saturating_duration_since(now)));
    }
}
/// Intelephense's last diagnosis of `file` when it is for the text tocapu sent last and no
/// text, file change or symbol re-read came after it; `None` otherwise, so that a file not
/// diagnosed for its text is never taken as clean, nor one diagnosed while another open
/// document still had the symbols of an earlier text (the server resolves names against
/// those).
fn intelephense_stored(client: &Client, file: &Path) -> Option<Vec<Value>> {
    let sent_at = client.sent_at(file)?;
    stored_current(sent_at, &lock(&client.state), file)
}
/// `intelephense_stored` once the text's sending time is known.
fn stored_current(sent_at: Instant, state: &State, file: &Path) -> Option<Vec<Value>> {
    let pushed_at = state.diagnostic_push_at.get(file).copied()?;
    let items = state.diagnostics.get(file).cloned()?;
    let current = state.diagnosed_with.get(file) == Some(&state.definitions);
    (pushed_at >= sent_at && current).then_some(items)
}
/// Tells Intelephense of a save of `file` once the pushes a didOpen can still bring (a
/// clear of what the server held) had 50 ms to arrive.
fn intelephense_saved(client: &Client, file: &Path) {
    std::thread::sleep(Duration::from_millis(50));
    client.saved(file);
}
/// For one PHP file the edit tools and the diagnostics tool ask about: when its text was
/// sent, or no current diagnosis of its text is held, the server first reads the symbols of
/// the open documents it has not read since their text changed (Client::take_symbols), so
/// that it diagnoses with the new names; a file whose text it holds gets it sent again
/// (Client::touch), since the server keeps a diagnosis until the text changes (measured: a
/// save alone published nothing). Then a save is told of and the caller waits for the push
/// (intelephense_diagnostics). A current held diagnosis is the answer and nothing is sent.
fn intelephense_edit(client: &Client, file: &Path, text_sent: bool, deadline: Instant) -> bool {
    if !text_sent && intelephense_stored(client, file).is_some() {
        return false;
    }
    client.take_symbols(deadline, Some(file));
    if !text_sent {
        let _ = client.touch(file);
    }
    intelephense_saved(client, file);
    true
}
/// typescript-language-server has no pull diagnostics and its pushes carry no version and no end
/// mark, so the answer is asked from tsserver itself through the server's `typescript.tsserverRequest`.
fn tsserver_diagnostics(client: &Client, file: &Path, end: Instant) -> Option<Vec<Value>> {
    let path = file.to_string_lossy().replace('\\', "/");
    let mut out = Vec::new();
    for command in ["syntacticDiagnosticsSync", "semanticDiagnosticsSync"] {
        let answer = client
            .request(
                "workspace/executeCommand",
                crate::lsp::obj(vec![
                    ("command", crate::lsp::s("typescript.tsserverRequest")),
                    (
                        "arguments",
                        Value::Arr(vec![
                            crate::lsp::s(command),
                            crate::lsp::obj(vec![("file", crate::lsp::s(&path))]),
                        ]),
                    ),
                ]),
                end.saturating_duration_since(Instant::now()),
            )
            .ok()?;
        out.extend(tsserver_items(&answer)?);
    }
    Some(out)
}
/// tsserver diagnostics (`text`, `category`, 1-based `start.line`) in the LSP shape the rest reads.
fn tsserver_items(answer: &Value) -> Option<Vec<Value>> {
    let body = answer.get("body").unwrap_or(answer).as_array()?;
    Some(
        body.iter()
            .map(|d| {
                let severity = match d.str_at("category") {
                    Some("error") => 1.0,
                    Some("warning") => 2.0,
                    _ => 4.0,
                };
                let line = number(d.get("start").and_then(|s| s.get("line"))).saturating_sub(1);
                crate::lsp::obj(vec![
                    ("severity", Value::Num(severity)),
                    ("code", d.get("code").cloned().unwrap_or(Value::Null)),
                    ("message", crate::lsp::s(d.str_at("text").unwrap_or(""))),
                    (
                        "range",
                        crate::lsp::obj(vec![(
                            "start",
                            crate::lsp::obj(vec![("line", Value::Num(line as f64))]),
                        )]),
                    ),
                ])
            })
            .collect(),
    )
}
fn diagnostic_key(item: &Value) -> (String, String) {
    let code = match item.get("code") {
        Some(Value::Str(s)) => s.clone(),
        Some(Value::Num(n)) => n.to_string(),
        _ => String::new(),
    };
    (code, item.str_at("message").unwrap_or("").to_owned())
}
/// Of several errors with one text, those inside the edited lines are taken as the new ones.
fn new_errors<'a>(
    before: &[Value],
    after: &'a [Value],
    edited: Option<(usize, usize)>,
) -> Vec<&'a Value> {
    let line = |v: &Value| {
        number(
            v.get("range")
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line")),
        ) as usize
    };
    let inside = |v: &Value| edited.is_some_and(|(a, b)| (a..=b).contains(&line(v)));
    let mut counts = HashMap::new();
    for item in before.iter().filter(|v| number(v.get("severity")) == 1) {
        *counts.entry(diagnostic_key(item)).or_insert(0usize) += 1;
    }
    let mut result = Vec::new();
    let mut errors: Vec<_> = after
        .iter()
        .filter(|v| number(v.get("severity")) == 1)
        .collect();
    errors.sort_by_key(|v| inside(v));
    for item in errors {
        let count = counts.entry(diagnostic_key(item)).or_insert(0);
        if *count > 0 {
            *count -= 1;
        } else {
            result.push(item);
        }
    }
    result.sort_by_key(|v| line(v));
    result
}
fn format_edit_diagnostics(
    language: Lang,
    before: Option<&[Value]>,
    after: Option<&[Value]>,
    edited: Option<(usize, usize)>,
) -> String {
    let Some(before) = before else {
        return "diagnostics skipped: the state before the edit was not available in time".into();
    };
    let Some(after) = after else {
        return format!(
            "diagnostics not ready ({}); call diagnostics",
            language.display()
        );
    };
    let label = if language == Lang::Vue {
        "typescript-language-server + @vue/typescript-plugin"
    } else if language == Lang::Rust {
        "rust-analyzer; cargo check not waited for"
    } else {
        language.display()
    };
    let errors = new_errors(before, after, edited);
    let warnings = after
        .iter()
        .filter(|v| number(v.get("severity")) == 2)
        .count();
    let suffix = if warnings > 0 {
        format!("; {warnings} warnings in the file")
    } else {
        String::new()
    };
    if errors.is_empty() {
        return format!("no new errors ({label}){suffix}");
    }
    let mut output = format!(
        "{} new error{} ({label}){suffix}:",
        errors.len(),
        if errors.len() == 1 { "" } else { "s" }
    );
    for item in errors.iter().take(10) {
        let line = number(
            item.get("range")
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line")),
        ) + 1;
        let message = item
            .str_at("message")
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("");
        output.push_str(&format!("\n  {line}: {message}"));
    }
    if errors.len() > 10 {
        output.push_str(&format!("\n  … {} more", errors.len() - 10));
    }
    output
}
fn diagnostics_not_ready(server: &str) -> String {
    format!("diagnostics not ready: {server} has not reported on this file yet; call again")
}
fn pull_diagnostic(client: &Client, file: &Path, deadline: Instant) -> Result<Value, Error> {
    let pull_deadline = (Instant::now() + Duration::from_secs(4)).min(deadline);
    let mut result = Err(Error::Timeout);
    for attempt in 0..=3 {
        let remaining = pull_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        result = client.request(
            "textDocument/diagnostic",
            crate::lsp::obj(vec![(
                "textDocument",
                crate::lsp::obj(vec![("uri", crate::lsp::s(&crate::lsp::uri(file)))]),
            )]),
            remaining,
        );
        // sourcekit-lsp says "Internal SourceKit error" while it takes in a changed database.
        let again = match &result {
            Err(Error::Rpc(-32801 | -32802, _)) => true,
            Err(Error::Rpc(_, message)) => message.contains("Internal SourceKit error"),
            _ => false,
        };
        if again && attempt < 3 {
            let pause = Duration::from_millis(200);
            if pull_deadline.saturating_duration_since(Instant::now()) < pause {
                result = Err(Error::Timeout);
                break;
            }
            std::thread::sleep(pause);
        } else {
            break;
        }
    }
    result
}
fn pushed_or_pulled(
    text_sent: bool,
    before: u64,
    result: &Result<Value, Error>,
    client: &Client,
    file: &Path,
    deadline: Instant,
) -> Result<(Vec<Value>, Vec<Value>), ()> {
    let (count, stored) = push_snapshot(client, file);
    match choose_diagnostics(classify_pull(result), text_sent, before, count, false) {
        DiagChoice::UsePull => {
            let pulled = result
                .as_ref()
                .ok()
                .and_then(|report| report.get("items"))
                .and_then(Value::as_array)
                .map(<[Value]>::to_vec)
                .unwrap_or_default();
            Ok((pulled, stored))
        }
        DiagChoice::UseStored => Ok((Vec::new(), stored)),
        DiagChoice::WaitForPush => Ok((
            Vec::new(),
            wait_for_diagnostic_push(client, file, before, deadline)?,
        )),
        DiagChoice::NotReady => Err(()),
    }
}
fn wait_for_diagnostic_push(
    client: &Client,
    file: &Path,
    before: u64,
    deadline: Instant,
) -> Result<Vec<Value>, ()> {
    let limit = (Instant::now() + Duration::from_secs(8)).min(deadline);
    loop {
        let (count, stored) = push_snapshot(client, file);
        let expired = Instant::now() >= limit;
        match choose_diagnostics(PullAttempt::Failed, true, before, count, expired) {
            DiagChoice::UseStored => return Ok(stored),
            DiagChoice::NotReady => return Err(()),
            DiagChoice::UsePull | DiagChoice::WaitForPush => {
                let left = limit.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(());
                }
                std::thread::sleep(Duration::from_millis(50).min(left));
            }
        }
    }
}
fn diagnostic_label(language: Lang, flycheck: crate::lsp::Flycheck) -> String {
    match language {
        Lang::Rust => {
            let status = match flycheck {
                crate::lsp::Flycheck::Finished => "finished",
                crate::lsp::Flycheck::Running => "still running",
                crate::lsp::Flycheck::NotRun => "not run",
            };
            format!("rust-analyzer; cargo check {status}")
        }
        other => other.display().to_string(),
    }
}
#[allow(clippy::too_many_arguments)]
fn format_diagnostics(
    path: &str,
    text: &str,
    encoding: &str,
    pulled: &[Value],
    pushed: &[Value],
    errors_only: bool,
    server: &str,
) -> String {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for item in pulled.iter().chain(pushed) {
        let severity = number(item.get("severity"));
        if severity != 1 && (severity != 2 || errors_only) {
            continue;
        }
        let Some(message) = item.str_at("message") else {
            continue;
        };
        let Some(start) = item.get("range").and_then(|r| r.get("start")) else {
            continue;
        };
        let line = number(start.get("line"));
        let character = number(start.get("character"));
        if !seen.insert((line, character, severity, message.to_owned())) {
            continue;
        }
        let code = match item.get("code") {
            Some(Value::Str(s)) => Some(s.clone()),
            Some(Value::Num(n)) => Some(n.to_string()),
            _ => None,
        };
        entries.push((line, character, severity, message, code));
    }
    entries.sort_by_key(|e| (e.0, e.1));
    let errors = entries.iter().filter(|e| e.2 == 1).count();
    let warnings = entries.len() - errors;
    let count =
        |n, singular: &str, plural: &str| format!("{n} {}", if n == 1 { singular } else { plural });
    let counts = if errors_only {
        if errors == 0 {
            "no errors".into()
        } else {
            count(errors, "error", "errors")
        }
    } else if entries.is_empty() {
        "no errors or warnings".into()
    } else {
        format!(
            "{}, {}",
            count(errors, "error", "errors"),
            count(warnings, "warning", "warnings")
        )
    };
    let mut output = vec![format!("{path}: {counts} ({server})")];
    let lines: Vec<_> = text.lines().collect();
    for (line, character, severity, message, code) in entries.iter().take(200) {
        let source = usize::try_from(*line)
            .ok()
            .and_then(|n| lines.get(n))
            .copied()
            .unwrap_or("");
        let column = character_column(source, *character, encoding);
        let message: String = message
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        let code = code
            .as_ref()
            .map_or_else(String::new, |c| format!(" [{c}]"));
        output.push(format!(
            "  {} {}:{column} {message}{code}",
            if *severity == 1 { 'E' } else { 'W' },
            line.saturating_add(1)
        ));
    }
    if entries.len() > 200 {
        output.push(format!("… {} more not shown", entries.len() - 200));
    }
    output.join("\n")
}
fn bool_arg(args: Option<&Value>, key: &str) -> Result<bool, String> {
    match args.and_then(|v| v.get(key)) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("{key} must be a boolean")),
    }
}
fn positive_arg(args: Option<&Value>, key: &str, default: usize) -> Result<usize, String> {
    match args.and_then(|v| v.get(key)) {
        None => Ok(default),
        Some(Value::Num(n))
            if n.is_finite() && *n >= 1.0 && n.fract() == 0.0 && *n < usize::MAX as f64 =>
        {
            Ok(*n as usize)
        }
        _ => Err(format!("{key} must be an integer of at least 1")),
    }
}
struct RenameFile {
    file: PathBuf,
    rel: String,
    bom: bool,
    text: String,
    new_text: String,
    fingerprint: crate::edit::Fingerprint,
    edits: Vec<crate::edit::TextEdit>,
}

/// A range as the client sends it.
fn range_value(range: crate::edit::Range) -> Value {
    let position = |p: crate::edit::Position| {
        crate::lsp::obj(vec![
            ("line", Value::Num(p.line as f64)),
            ("character", Value::Num(p.character as f64)),
        ])
    };
    crate::lsp::obj(vec![
        ("start", position(range.start)),
        ("end", position(range.end)),
    ])
}

/// The symbol at `wanted` (a name path) in `tree`, with its siblings and the names
/// above it: the path of the namespace and class it is in.
fn php_locate<'a>(
    symbols: &'a [Value],
    path: &mut Vec<&'a str>,
    wanted: &str,
) -> Option<(&'a Value, &'a [Value], Vec<String>)> {
    for symbol in symbols {
        let Some(name) = symbol.str_at("name") else {
            continue;
        };
        let components: Vec<_> = name.split('/').collect();
        path.extend(components.iter().copied());
        if path.join("/") == wanted {
            let above = path[..path.len() - components.len()]
                .iter()
                .map(|s| s.to_string())
                .collect();
            return Some((symbol, symbols, above));
        }
        if let Some(children) = symbol.get("children").and_then(Value::as_array)
            && let Some(found) = php_locate(children, path, wanted)
        {
            return Some(found);
        }
        for _ in components {
            path.pop();
        }
    }
    None
}

/// The first class-like symbol in `tree` that `accepts`.
fn php_find_class<'a>(tree: &'a [Value], accept: &impl Fn(&'a Value) -> bool) -> Option<&'a Value> {
    for symbol in tree {
        if crate::php::class_like(kind(number(symbol.get("kind")))) && accept(symbol) {
            return Some(symbol);
        }
        if let Some(children) = symbol.get("children").and_then(Value::as_array)
            && let Some(found) = php_find_class(children, accept)
        {
            return Some(found);
        }
    }
    None
}

/// The other class-likes a file's outline declares (through its namespaces, not inside
/// another class-like): they move with the file of a renamed class-like. By kind number,
/// since Intelephense names a trait 2 and a namespace 3, both "module" in `kind`.
fn other_class_likes(tree: &[Value], old: &str) -> Vec<String> {
    let mut out = Vec::new();
    each_symbol(tree, &mut |symbol| {
        if matches!(number(symbol.get("kind")), 2 | 5 | 10 | 11 | 23)
            && let Some(name) = symbol.str_at("name")
            && !name.eq_ignore_ascii_case(old)
        {
            out.push(name.to_owned());
        }
    });
    out
}

/// The file (canonical) and range of a `Location`.
fn php_location(location: &Value) -> Option<(PathBuf, crate::edit::Range)> {
    let path = crate::lsp::decode_file_uri(location.str_at("uri")?)?;
    let path = canonical(&path).unwrap_or(path);
    Some((path, lsp_range(location.get("range")?)?))
}

/// The locations of a method's references, each as the range it covers.
fn php_marked(locations: &[Value]) -> Vec<(PathBuf, crate::edit::Range)> {
    locations.iter().filter_map(php_location).collect()
}

/// What `definition`, `implementation` or `references` answered: one location or many.
fn php_locations(result: &Value) -> Vec<(PathBuf, crate::edit::Range)> {
    match result {
        Value::Arr(items) => items.iter().filter_map(php_location).collect(),
        location @ Value::Obj(_) => php_location(location).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn php_overlaps(a: crate::edit::Range, b: crate::edit::Range) -> bool {
    let key = |p: crate::edit::Position| (p.line, p.character);
    key(a.start) <= key(b.end) && key(b.start) <= key(a.end)
}

/// Where a parent class is declared.
enum Parent {
    /// Inside the project: its file, text, symbol tree and the class's own symbol.
    Here(PathBuf, String, Value, Value),
    /// Outside: its file and the range the server gave for the class.
    Outside(PathBuf, crate::edit::Range),
    Missing,
}

/// The class hierarchy walk of a PHP method rename (§3.7): every method in another
/// class that overrides or implements the renamed one must be among its references,
/// or the two would end with different names for one method. Intelephense lists the
/// overriding methods among the references of the method; the classes are found
/// through the references of the class's name (`extends` lines) and `definition`.
struct PhpWalk<'a> {
    root: &'a Path,
    language: Lang,
    client: Arc<Client>,
    encoding: &'a str,
    old: &'a str,
    marked: Vec<(PathBuf, crate::edit::Range)>,
    deadline: Instant,
    classes: usize,
}

impl PhpWalk<'_> {
    fn refuse(&self, why: String) -> String {
        format!("not renamed: {why}; nothing was changed")
    }
    fn shows(&self, path: &Path, range: crate::edit::Range) -> String {
        let line = range.start.line + 1;
        inside_root(self.root, path).map_or_else(
            || format!("{}:{line}", path.display()),
            |rel| format!("{rel}:{line}"),
        )
    }
    /// The lines the answer gets for a method: what was checked, and what was not.
    fn hierarchy(
        &mut self,
        tools: &Tools,
        file: &Path,
        tree: &[Value],
        selected: &Found,
    ) -> Result<Vec<String>, String> {
        let Some((class_path, _)) = selected.path.rsplit_once('/') else {
            return Ok(vec![
                "overrides in other classes not checked: the method is in no class".into(),
            ]);
        };
        let mut notes = Vec::new();
        let Some((class, _, _)) = php_locate(tree, &mut Vec::new(), class_path) else {
            return Ok(vec![
                "overrides in other classes not checked: the class is not in the symbol tree"
                    .into(),
            ]);
        };
        if kind(number(class.get("kind"))) == "module" {
            // Intelephense reports a trait as a module; the classes using it are not listed.
            notes.push(format!(
                "overrides in other classes not checked: {} is a trait",
                class.str_at("name").unwrap_or("?")
            ));
            return Ok(notes);
        }
        let (_, text) = crate::edit::read_source(file).map_err(|e| e.to_string())?;
        let mut above = 0;
        self.up(
            tools,
            file,
            &text,
            class,
            0,
            &mut Vec::new(),
            &mut above,
            &mut notes,
        )?;
        self.down(tools, file, class, &mut Vec::new(), &mut notes)?;
        let below = self.classes;
        let implementations = self.implementations(file, selected)?;
        let how = if self
            .client
            .implementation_provider
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            "through textDocument/implementation and the references of each class's name"
        } else {
            "through the references of each class's name; the server offers no implementation request"
        };
        notes.insert(
                0,
                format!(
                    "overrides in other classes: {above} above and {below} below checked {how}{implementations}; a class the server did not index is not seen"
                ),
            );
        Ok(notes)
    }
    /// A file's text and symbol tree, opened in its server.
    fn symbols(&mut self, tools: &Tools, file: &Path) -> Result<(String, Value), String> {
        let (_, text) = crate::edit::read_source(file).map_err(|e| e.to_string())?;
        let (server, _) = server_root(file, self.root, self.language);
        let client = tools.open_symbols(&server, self.language, file, &text, self.deadline)?;
        client.sync_open().map_err(|e| e.to_string())?;
        client.open(file, &text).map_err(|e| e.to_string())?;
        let tree = client
            .symbols(file, self.deadline)
            .map_err(|e| e.to_string())?;
        Ok((text, normalize_symbols(tree, self.language)))
    }
    /// Where the class-like named at `position` of `file` is declared:
    /// `textDocument/definition`, then `workspace/symbol` for the exact name.
    fn resolve(
        &mut self,
        tools: &Tools,
        file: &Path,
        position: &Value,
        name: &str,
    ) -> Result<Parent, String> {
        let timeout = self.deadline.saturating_duration_since(Instant::now());
        let mut found = self
            .client
            .request(
                "textDocument/definition",
                crate::lsp::obj(vec![
                    (
                        "textDocument",
                        crate::lsp::obj(vec![("uri", crate::lsp::s(&crate::lsp::uri(file)))]),
                    ),
                    ("position", position.clone()),
                ]),
                timeout,
            )
            .ok()
            .map(|result| php_locations(&result))
            .unwrap_or_default()
            .into_iter()
            .next();
        if found.is_none() {
            let bare = name.trim_start_matches('\\');
            let query = bare.rsplit('\\').next().unwrap_or(bare);
            if let Ok(items) = self.client.request(
                "workspace/symbol",
                crate::lsp::obj(vec![("query", crate::lsp::s(query))]),
                timeout,
            ) && let Some(hit) = items.as_array().and_then(|items| {
                items.iter().find(|item| {
                    item.str_at("name")
                        .is_some_and(|n| n.eq_ignore_ascii_case(bare))
                        && crate::php::class_like(kind(number(item.get("kind"))))
                })
            }) && let Some(location) = hit.get("location")
            {
                found = php_location(location);
            }
        }
        let Some((path, range)) = found else {
            return Ok(Parent::Missing);
        };
        if inside_root(self.root, &path).is_none() {
            return Ok(Parent::Outside(path, range));
        }
        let (text, tree) = self.symbols(tools, &path)?;
        let key = |p: crate::edit::Position| (p.line, p.character);
        let target = range.start;
        let Some(symbol) = php_find_class(tree.as_array().unwrap_or(&[]), &|symbol| {
            symbol
                .get("range")
                .and_then(lsp_range)
                .is_some_and(|r| key(r.start) <= key(target) && key(target) <= key(r.end))
        })
        .cloned() else {
            return Ok(Parent::Missing);
        };
        Ok(Parent::Here(path, text, tree, symbol))
    }
    /// Upward: every parent the class names must not declare the method unrenamed.
    #[allow(clippy::too_many_arguments)]
    fn up(
        &mut self,
        tools: &Tools,
        file: &Path,
        text: &str,
        class: &Value,
        depth: usize,
        visited: &mut Vec<(PathBuf, u64, u64)>,
        count: &mut usize,
        notes: &mut Vec<String>,
    ) -> Result<(), String> {
        let old = self.old;
        let Some(selection) = class.get("selectionRange").and_then(lsp_range) else {
            return Ok(());
        };
        let key = (
            file.to_path_buf(),
            selection.start.line,
            selection.start.character,
        );
        if depth > 8 || visited.contains(&key) {
            return Ok(());
        }
        visited.push(key);
        let (_, sel_end) = crate::edit::range_bytes(text, selection, self.encoding)
            .map_err(|e| self.refuse(format!("{}: {e}", relative(self.root, file))))?;
        let clause_end = text[sel_end..]
            .find('{')
            .map_or(text.len(), |at| sel_end + at)
            .min(sel_end + 4000);
        let class_name = class.str_at("name").unwrap_or("?").to_owned();
        for (parent, offset) in crate::php::declaration_parents(&text[sel_end..clause_end]) {
            let Some(position) = crate::edit::byte_position(text, sel_end + offset, self.encoding)
            else {
                continue;
            };
            let position = crate::lsp::obj(vec![
                ("line", Value::Num(position.line as f64)),
                ("character", Value::Num(position.character as f64)),
            ]);
            match self.resolve(tools, file, &position, &parent)? {
                Parent::Here(pfile, ptext, _ptree, psymbol) => {
                    let pname = psymbol.str_at("name").unwrap_or(&parent).to_owned();
                    if let Some(member) = crate::php::member(&psymbol, self.old) {
                        let known = member
                            .get("selectionRange")
                            .and_then(lsp_range)
                            .is_some_and(|sel| {
                                self.marked
                                    .iter()
                                    .any(|(p, r)| *p == pfile && r.start == sel.start)
                            });
                        if !known {
                            return Err(self.refuse(format!(
                                    "{pname}::{old} ({}) is overridden or implemented by {class_name}::{old} and is not among the references; renaming one would leave the other with the old name",
                                    member
                                        .get("selectionRange")
                                        .and_then(lsp_range)
                                        .map(|sel| self.shows(&pfile, sel))
                                        .unwrap_or_else(|| relative(self.root, &pfile))
                                )));
                        }
                    }
                    *count += 1;
                    self.up(
                        tools,
                        &pfile,
                        &ptext,
                        &psymbol,
                        depth + 1,
                        visited,
                        count,
                        notes,
                    )?;
                }
                Parent::Outside(pfile, range) => {
                    // The server gives no symbols for a file outside the project: its text says
                    // whether the parent declares the method.
                    let body = crate::edit::read_source(&pfile).ok().and_then(|(_, text)| {
                        crate::edit::range_bytes(&text, range, self.encoding)
                            .map(|(a, b)| text[a..b].to_owned())
                            .ok()
                    });
                    if let Some(line) = body
                        .as_deref()
                        .and_then(|b| crate::php::declares_method(b, self.old))
                    {
                        return Err(self.refuse(format!(
                                "{parent} ({}:{line}) is outside the project and declares {old}, which {class_name} overrides; renaming one would leave the other with the old name",
                                relative(self.root, &pfile)
                            )));
                    }
                    notes.push(format!(
                        "overrides above {parent} not checked: {} is outside the project",
                        self.shows(&pfile, range)
                    ));
                }
                Parent::Missing => notes.push(format!(
                    "overrides above {parent} not checked: the class was not found"
                )),
            }
        }
        Ok(())
    }
    /// Downward: the classes that extend or implement the class, through the references
    /// of its name, and theirs.
    fn down(
        &mut self,
        tools: &Tools,
        file: &Path,
        class: &Value,
        visited: &mut Vec<(PathBuf, u64, u64)>,
        notes: &mut Vec<String>,
    ) -> Result<(), String> {
        let old = self.old;
        let Some(selection) = class.get("selectionRange").and_then(lsp_range) else {
            return Ok(());
        };
        let key = (
            file.to_path_buf(),
            selection.start.line,
            selection.start.character,
        );
        if visited.contains(&key) {
            return Ok(());
        }
        visited.push(key);
        let position = class
            .get("selectionRange")
            .and_then(|r| r.get("start"))
            .cloned()
            .unwrap_or(Value::Null);
        let class_name = class.str_at("name").unwrap_or("?").to_owned();
        let Ok(result) = self.client.references(file, position, self.deadline, true) else {
            notes.push(format!(
                    "overrides below {class_name} not checked: the references of the class were not answered"
                ));
            return Ok(());
        };
        for (path, range) in php_locations(&result) {
            if inside_root(self.root, &path).is_none() {
                continue;
            }
            let Ok((_, text)) = crate::edit::read_source(&path) else {
                continue;
            };
            let Ok((a, _)) = crate::edit::range_bytes(&text, range, self.encoding) else {
                continue;
            };
            let Some(child) = crate::php::child_declaration(&text, a) else {
                continue;
            };
            let Ok((_, tree)) = self.symbols(tools, &path) else {
                continue;
            };
            let Some(symbol) = php_find_class(tree.as_array().unwrap_or(&[]), &|symbol| {
                symbol
                    .str_at("name")
                    .is_some_and(|n| n.eq_ignore_ascii_case(&child))
            }) else {
                continue;
            };
            if self.classes >= 24 {
                notes.push(
                        "overrides in classes further below not checked: more than 24 classes extend this one"
                            .into(),
                    );
                return Ok(());
            }
            self.classes += 1;
            if let Some(member) = crate::php::member(symbol, self.old)
                && let Some(sel) = member.get("selectionRange").and_then(lsp_range)
                && !self
                    .marked
                    .iter()
                    .any(|(p, r)| *p == path && r.start == sel.start)
            {
                return Err(self.refuse(format!(
                        "{child}::{old} ({}) overrides or implements {class_name}::{old} and is not among the references; renaming one would leave the other with the old name",
                        self.shows(&path, sel)
                    )));
            }
            self.down(tools, &path, symbol, visited, notes)?;
        }
        Ok(())
    }
    /// `textDocument/implementation`, where the server offers it: every method it
    /// names must be among the references too.
    fn implementations(&mut self, file: &Path, selected: &Found) -> Result<String, String> {
        if !self
            .client
            .implementation_provider
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(String::new());
        }
        let timeout = self.deadline.saturating_duration_since(Instant::now());
        let Ok(result) = self.client.request(
            "textDocument/implementation",
            crate::lsp::obj(vec![
                (
                    "textDocument",
                    crate::lsp::obj(vec![("uri", crate::lsp::s(&crate::lsp::uri(file)))]),
                ),
                ("position", selected.position.clone()),
            ]),
            timeout,
        ) else {
            return Ok("; implementation was not answered".into());
        };
        let locations = php_locations(&result);
        for (path, range) in &locations {
            if !self
                .marked
                .iter()
                .any(|(p, r)| p == path && php_overlaps(*r, *range))
            {
                return Err(self.refuse(format!(
                        "{} implements or overrides this method and is not among the references; renaming one would leave the other with the old name",
                        self.shows(path, *range)
                    )));
            }
        }
        Ok(format!(
            ", {n} through textDocument/implementation",
            n = locations.len()
        )
        .replace(", 0 through textDocument/implementation", ""))
    }
}

fn rename_files(
    root: &Path,
    client: &Client,
    result: &Value,
    encoding: &str,
    planned: Option<&BTreeMap<PathBuf, String>>,
) -> Result<Vec<RenameFile>, String> {
    let mut entries: Vec<(&str, Option<u64>, &[Value])> = Vec::new();
    if let Some(changes) = result.get("documentChanges").and_then(Value::as_array) {
        for change in changes {
            if change.get("kind").is_some() {
                return Err("not renamed: resource operation; nothing was changed".into());
            }
            let doc = change
                .get("textDocument")
                .ok_or("not renamed: invalid document edit; nothing was changed")?;
            let uri = doc
                .str_at("uri")
                .ok_or("not renamed: missing URI; nothing was changed")?;
            let version = match doc.get("version") {
                Some(Value::Num(n)) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
                Some(Value::Null) | None => None,
                _ => {
                    return Err(format!(
                        "not renamed: {uri}: invalid version; nothing was changed"
                    ));
                }
            };
            let edits = change
                .get("edits")
                .and_then(Value::as_array)
                .ok_or("not renamed: invalid edits; nothing was changed")?;
            entries.push((uri, version, edits));
        }
    } else if let Some(Value::Obj(changes)) = result.get("changes") {
        for (uri, edits) in changes {
            entries.push((
                uri,
                None,
                edits
                    .as_array()
                    .ok_or("not renamed: invalid edits; nothing was changed")?,
            ));
        }
    }
    if entries.is_empty() || entries.iter().all(|(_, _, edits)| edits.is_empty()) {
        return Err("not renamed: the language server returned no edits".into());
    }
    let mut grouped: BTreeMap<PathBuf, RenameFile> = BTreeMap::new();
    for (uri, version, edits) in entries {
        let path = crate::lsp::decode_file_uri(uri)
            .ok_or_else(|| format!("not renamed: {uri}: invalid file URI; nothing was changed"))?;
        let fail = |reason: &str| {
            format!(
                "not renamed: {}: {reason}; nothing was changed",
                path.display()
            )
        };
        // Only the part below the session root counts: the project itself may live under a `target`.
        let below = inside_root(root, &path).ok_or_else(|| fail("outside the project root"))?;
        if below.split(['/', '\\']).any(|c| {
            matches!(
                c,
                "node_modules" | "target" | "vendor" | ".venv" | "site-packages" | ".git"
            )
        }) {
            return Err(fail("dependency or build directory"));
        }
        let file = checked_path(root, &path.to_string_lossy())
            .map_err(|_| fail("outside the project root or inaccessible"))?;
        let rel = relative(root, &file);
        if let (Some(expected), Some(actual)) = (version, client.version(&file))
            && expected != actual
        {
            return Err(fail("document version differs"));
        }
        if !grouped.contains_key(&file) {
            if std::fs::metadata(&file)
                .map_err(|e| fail(&e.to_string()))?
                .permissions()
                .readonly()
            {
                return Err(fail("read-only file"));
            }
            let fingerprint = crate::edit::fingerprint(&file).map_err(|e| fail(&e))?;
            let (bom, text) = crate::edit::read_source(&file).map_err(|e| fail(&e))?;
            if crate::edit::fingerprint(&file).map_err(|e| fail(&e))? != fingerprint {
                return Err(fail("file changed while reading"));
            }
            // Ranges tocapu worked out itself hold for the text it read then.
            if let Some(texts) = planned
                && texts
                    .get(&file)
                    .is_none_or(|t| t.strip_prefix('\u{feff}').unwrap_or(t) != text)
            {
                return Err(fail("file changed during the rename; call again"));
            }
            grouped.insert(
                file.clone(),
                RenameFile {
                    file: file.clone(),
                    rel,
                    bom,
                    text,
                    new_text: String::new(),
                    fingerprint,
                    edits: Vec::new(),
                },
            );
        }
        let item = grouped.get_mut(&file).expect("inserted above");
        for edit in edits {
            let range = edit
                .get("range")
                .and_then(strict_rename_range)
                .ok_or_else(|| fail("invalid range"))?;
            let new_text = edit
                .str_at("newText")
                .ok_or_else(|| fail("invalid replacement"))?
                .to_owned();
            item.edits.push(crate::edit::TextEdit { range, new_text });
        }
    }
    let mut files = Vec::new();
    for (_, mut f) in grouped {
        if f.edits.is_empty() {
            continue;
        }
        f.new_text = crate::edit::apply_text_edits(&f.text, &f.edits, encoding)
            .map_err(|e| format!("not renamed: {}: {e}; nothing was changed", f.rel))?;
        files.push(f);
    }
    Ok(files)
}

fn strict_rename_range(value: &Value) -> Option<crate::edit::Range> {
    fn position(value: &Value) -> Option<crate::edit::Position> {
        fn integer(value: Option<&Value>) -> Option<u64> {
            match value {
                Some(Value::Num(n))
                    if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n < u64::MAX as f64 =>
                {
                    Some(*n as u64)
                }
                _ => None,
            }
        }
        Some(crate::edit::Position {
            line: integer(value.get("line"))?,
            character: integer(value.get("character"))?,
        })
    }
    Some(crate::edit::Range {
        start: position(value.get("start")?)?,
        end: position(value.get("end")?)?,
    })
}

/// How many of a rename's files get diagnostics before and after the writes (§3.7 steps 6
/// and 7); the declaring file and the headers first.
const DIAGNOSTICS_FILES: usize = 20;
/// What those diagnostics may take together. A file whose state was not had by then is
/// reported as not checked, never as clean, and the writes are complete either way.
const DIAGNOSTICS_BUDGET: Duration = Duration::from_secs(10);

fn rename_diagnostics(
    language: Lang,
    files: &[RenameFile],
    attempted: &[bool],
    before: &[Option<Vec<Value>>],
    after: &[Option<Vec<Value>>],
) -> String {
    let label = if language == Lang::Vue {
        "typescript-language-server + @vue/typescript-plugin"
    } else if language == Lang::Rust {
        "rust-analyzer; cargo check not waited for"
    } else {
        language.display()
    };
    if files.is_empty() {
        return format!("no new errors ({label})");
    }
    // A file counts as checked only with its state before and after the writes.
    let checked: Vec<usize> = (0..files.len().min(before.len()).min(after.len()))
        .filter(|&i| before[i].is_some() && after[i].is_some())
        .collect();
    // The others: those whose diagnostics were asked for and not had in time, and those
    // beyond the limit. Neither is claimed clean.
    let unchecked = |timed_out: bool| -> Vec<&RenameFile> {
        (0..files.len())
            .filter(|i| !checked.contains(i) && attempted.get(*i) == Some(&timed_out))
            .map(|i| &files[i])
            .collect()
    };
    let describe = |unchecked: &[&RenameFile], why: String| -> Option<String> {
        (!unchecked.is_empty()).then(|| {
            let names = unchecked
                .iter()
                .take(8)
                .map(|f| f.rel.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            let more = if unchecked.len() > 8 {
                format!(" · … {} more", unchecked.len() - 8)
            } else {
                String::new()
            };
            format!(
                "diagnostics of {} {} not checked ({why}): {names}{more}; call diagnostics",
                unchecked.len(),
                if unchecked.len() == 1 {
                    "file was"
                } else {
                    "files were"
                }
            )
        })
    };
    let not_checked: Vec<String> = [
        describe(
            &unchecked(true),
            format!(
                "the {} s for diagnostics ran out",
                DIAGNOSTICS_BUDGET.as_secs()
            ),
        ),
        describe(
            &unchecked(false),
            format!("a rename checks at most {DIAGNOSTICS_FILES} files"),
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if checked.is_empty() {
        return not_checked.join("\n  ");
    }
    let mut lines = Vec::new();
    for &i in &checked {
        for error in new_errors(
            before[i].as_deref().unwrap_or(&[]),
            after[i].as_deref().unwrap_or(&[]),
            None,
        ) {
            let line = number(
                error
                    .get("range")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line")),
            ) + 1;
            let message = error
                .str_at("message")
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            lines.push(format!("  {}:{line}: {message}", files[i].rel));
        }
    }
    let mut output = if lines.is_empty() {
        format!(
            "no new errors in {} {} ({label})",
            checked.len(),
            if checked.len() == 1 { "file" } else { "files" }
        )
    } else {
        format!(
            "{} new error{} ({label}):\n{}",
            lines.len(),
            if lines.len() == 1 { "" } else { "s" },
            lines
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    if !not_checked.is_empty() {
        output.push_str("\n  ");
        output.push_str(&not_checked.join("\n  "));
    }
    output
}

#[derive(Debug)]
struct SymbolSpan {
    range: crate::edit::Range,
    selection: crate::edit::Range,
}
#[derive(Debug)]
struct Found {
    path: String,
    kind: &'static str,
    first: u64,
    last: u64,
    name_line: u64,
    position: Value,
    own_name: String,
    language: Lang,
    encoding: String,
    span: Option<SymbolSpan>,
}
/// Whether `location` is the declaration itself: in `declaring`, its range around the
/// selection. Asked for with the references for PHP and left out of them.
fn is_declaration(location: &Value, declaring: &Path, selection: crate::edit::Range) -> bool {
    location
        .str_at("uri")
        .and_then(crate::lsp::decode_file_uri)
        .is_some_and(|path| path == declaring)
        && location
            .get("range")
            .and_then(lsp_range)
            .is_some_and(|range| crate::php::encloses(range, selection))
}
fn lsp_position(value: &Value) -> Option<crate::edit::Position> {
    value.get("character")?;
    Some(crate::edit::Position {
        line: number(value.get("line")),
        character: number(value.get("character")),
    })
}
pub(crate) fn lsp_range(value: &Value) -> Option<crate::edit::Range> {
    Some(crate::edit::Range {
        start: lsp_position(value.get("start")?)?,
        end: lsp_position(value.get("end")?)?,
    })
}
fn select_candidate<'a>(
    found: &'a [Found],
    name: &str,
    path: &str,
    line: Option<u64>,
) -> Result<&'a Found, String> {
    if found.is_empty() {
        return Err(format!("no symbol matches {name} in {path}"));
    }
    if let Some(n) = line {
        if let Some(item) = found
            .iter()
            .filter(|f| f.first <= n && n <= f.last)
            .min_by_key(|f| f.last.saturating_sub(f.first))
        {
            return Ok(item);
        }
    } else if let [one] = found {
        return Ok(one);
    }
    let mut message = if let Some(n) = line {
        format!("no candidate for {name} contains line {n} in {path}; candidates:")
    } else {
        format!(
            "{} symbols match {name} in {path}; call again with line:",
            found.len()
        )
    };
    for item in found {
        message.push_str(&format!(
            "\n  {path}:{}  {}  {}",
            item.name_line, item.kind, item.path
        ));
    }
    Err(message)
}
#[cfg(test)]
mod references_tests {
    use super::*;
    #[test]
    fn intelephense_stored_must_be_current() {
        let file = Path::new("/p/a.php");
        let mut st = State::default();
        let now = Instant::now();
        let items = crate::json::parse(r#"[{"message":"x","severity":1}]"#).unwrap();
        let items = items.as_array().map(<[Value]>::to_vec).unwrap();
        // Nothing pushed.
        assert!(stored_current(now, &st, file).is_none());
        st.diagnostic_push_at.insert(file.to_path_buf(), now);
        st.diagnostics.insert(file.to_path_buf(), items.clone());
        st.diagnosed_with.insert(file.to_path_buf(), st.definitions);
        assert_eq!(stored_current(now, &st, file), Some(items.clone()));
        // Diagnosed before the text was sent.
        assert!(stored_current(now + Duration::from_secs(1), &st, file).is_none());
        // A text, file change or symbol re-read came after the push: names may have moved.
        st.definitions += 1;
        assert!(stored_current(now, &st, file).is_none());
        // The push after that stands for the new texts.
        st.diagnosed_with.insert(file.to_path_buf(), st.definitions);
        assert_eq!(stored_current(now, &st, file), Some(items));
    }
    #[test]
    fn rename_diagnostic_states() {
        assert_eq!(
            rename_diagnostics(Lang::Go, &[], &[], &[], &[]),
            "no new errors (gopls)"
        );
        let file = |rel: &str| RenameFile {
            file: PathBuf::from(rel),
            rel: rel.to_owned(),
            bom: false,
            text: String::new(),
            new_text: String::new(),
            fingerprint: crate::edit::Fingerprint {
                size: 0,
                modified: std::time::SystemTime::UNIX_EPOCH,
                hash: 0,
            },
            edits: Vec::new(),
        };
        let files = vec![file("a.php"), file("b.php"), file("c.php")];
        let clean = || Some(Vec::new());
        let all = &[true, true, true];
        // Every file with both states: no word of files not checked.
        assert_eq!(
            rename_diagnostics(
                Lang::Php,
                &files,
                all,
                &[clean(), clean(), clean()],
                &[clean(), clean(), clean()]
            ),
            "no new errors in 3 files (intelephense)"
        );
        // A file whose state before or after was not had in time is counted, not claimed clean.
        assert_eq!(
            rename_diagnostics(
                Lang::Php,
                &files,
                all,
                &[clean(), None, clean()],
                &[clean(), clean(), None]
            ),
            "no new errors in 1 file (intelephense)\n  diagnostics of 2 files were not checked (the 10 s for diagnostics ran out): b.php · c.php; call diagnostics"
        );
        // A file beyond the limit of files checked is said so, apart from the timed-out ones.
        assert_eq!(
            rename_diagnostics(
                Lang::Php,
                &files,
                &[true, true, false],
                &[clean(), None, None],
                &[clean(), clean(), None]
            ),
            "no new errors in 1 file (intelephense)\n  diagnostics of 1 file was not checked (the 10 s for diagnostics ran out): b.php; call diagnostics\n  diagnostics of 1 file was not checked (a rename checks at most 20 files): c.php; call diagnostics"
        );
        // None had: no "no new errors" at all.
        let text = rename_diagnostics(
            Lang::Php,
            &files,
            all,
            &[None, None, clean()],
            &[None, None, None],
        );
        assert_eq!(
            text,
            "diagnostics of 3 files were not checked (the 10 s for diagnostics ran out): a.php · b.php · c.php; call diagnostics"
        );
        // A new error is listed with its file and line, only for the files checked.
        let error = crate::json::parse(
            r#"{"range":{"start":{"line":4,"character":0},"end":{"line":4,"character":1}},"message":"Undefined","severity":1}"#,
        )
        .unwrap();
        let text = rename_diagnostics(
            Lang::Php,
            &files,
            all,
            &[clean(), None, clean()],
            &[Some(vec![error]), None, clean()],
        );
        assert_eq!(
            text,
            "1 new error (intelephense):\n  a.php:5: Undefined\n  diagnostics of 1 file was not checked (the 10 s for diagnostics ran out): b.php; call diagnostics"
        );
    }
    #[test]
    fn rename_ranges_require_nonnegative_integers() {
        let valid = crate::json::parse(
            r#"{"start":{"line":0,"character":1},"end":{"line":0,"character":2}}"#,
        )
        .unwrap();
        let invalid = crate::json::parse(
            r#"{"start":{"line":-1,"character":1},"end":{"line":0,"character":2}}"#,
        )
        .unwrap();
        assert!(strict_rename_range(&valid).is_some());
        assert!(strict_rename_range(&invalid).is_none());
    }
    fn found(path: &str, first: u64, last: u64) -> Found {
        Found {
            path: path.into(),
            kind: "function",
            first,
            last,
            name_line: first,
            position: Value::Null,
            own_name: path.into(),
            language: Lang::Rust,
            encoding: "utf-16".into(),
            span: None,
        }
    }
    #[test]
    fn candidates() {
        assert!(
            select_candidate(&[], "f", "a.rs", None)
                .unwrap_err()
                .contains("no symbol matches")
        );
        let items = vec![found("f", 2, 8), found("f", 12, 20)];
        let err = match select_candidate(&items, "f", "a.rs", None) {
            Err(e) => e,
            Ok(_) => panic!("ambiguous"),
        };
        assert!(
            err.contains("2 symbols match f in a.rs; call again with line:\n  a.rs:2  function  f")
        );
        assert_eq!(
            select_candidate(&items, "f", "a.rs", Some(15)).map(|f| f.first),
            Ok(12)
        );
        assert!(
            select_candidate(&items, "f", "a.rs", Some(10))
                .err()
                .unwrap()
                .contains("no candidate for f contains line 10")
        );
        let nested = vec![found("outer", 1, 30), found("outer/f", 5, 10)];
        assert_eq!(
            select_candidate(&nested, "f", "a.rs", Some(6)).map(|f| f.first),
            Ok(5)
        );
    }
    #[test]
    fn roots() {
        #[cfg(windows)]
        {
            assert_eq!(
                inside_root(
                    Path::new(r"\\?\C:\Project"),
                    Path::new(r"c:\project\src\x.rs")
                ),
                Some("src/x.rs".into())
            );
            assert_eq!(
                inside_root(Path::new(r"C:\Project"), Path::new(r"C:\Project2\x.rs")),
                None
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                inside_root(Path::new("/project"), Path::new("/project/src/x.rs")),
                Some("src/x.rs".into())
            );
            assert_eq!(
                inside_root(Path::new("/project"), Path::new("/project2/x.rs")),
                None
            );
        }
    }
    #[test]
    fn enclosing() {
        let tree = crate::json::parse(r#"[{"name":"impl Client","range":{"start":{"line":0},"end":{"line":30}},"children":[{"name":"request","range":{"start":{"line":4},"end":{"line":10}}}]}]"#).unwrap();
        assert_eq!(enclosing_symbol(&tree, 6), "impl Client/request");
        assert_eq!(enclosing_symbol(&tree, 50), "-");
    }
    #[test]
    fn formatting() {
        let refs = vec![
            Reference {
                path: "b.rs".into(),
                line: 5,
                enclosing: "-".into(),
                text: " b ".into(),
            },
            Reference {
                path: "a.rs".into(),
                line: 2,
                enclosing: "f".into(),
                text: " a ".into(),
            },
            Reference {
                path: "a.rs".into(),
                line: 1,
                enclosing: "f".into(),
                text: " z ".into(),
            },
        ];
        let out = format_references("f", &refs, 1, Some("C:/outside.rs"), 1);
        assert!(out.starts_with("4 references to f in 2 files\na.rs\n  1  f  z\n  2  f  a"));
        assert!(out.contains("… 1 more references in 1 files not shown; raise max"));
        assert!(out.contains("(1 more in files outside the project: C:/outside.rs)"));
        assert_eq!(
            format_references("f", &[], 0, None, 100),
            "0 references to f"
        );
        assert!(
            format_references("f", &refs[..1], 0, None, 100)
                .starts_with("1 reference to f in 1 file")
        );
        let many: Vec<_> = (0..1000)
            .map(|line| Reference {
                path: "a".into(),
                line,
                enclosing: "f".into(),
                text: "x".repeat(160),
            })
            .collect();
        let out = format_references("f", &many, 0, None, 2000);
        assert!(out.chars().count() <= 20_000 && out.contains("more lines not shown"));
    }
}
fn enclosing_symbol(tree: &Value, line: u64) -> String {
    fn visit(
        symbols: &[Value],
        line: u64,
        path: &mut Vec<String>,
        best: &mut Option<(u64, usize, String)>,
    ) {
        for symbol in symbols {
            let Some(name) = symbol.str_at("name") else {
                continue;
            };
            path.push(name.to_string());
            let range = symbol
                .get("range")
                .or_else(|| symbol.get("location").and_then(|v| v.get("range")));
            if let Some(range) = range {
                let first =
                    number(range.get("start").and_then(|s| s.get("line"))).saturating_add(1);
                let last = number(range.get("end").and_then(|s| s.get("line"))).saturating_add(1);
                let size = last.saturating_sub(first);
                if first <= line
                    && line <= last
                    && best.as_ref().is_none_or(|(old, depth, _)| {
                        size < *old || (size == *old && path.len() > *depth)
                    })
                {
                    *best = Some((size, path.len(), path.join("/")));
                }
            }
            visit(
                symbol
                    .get("children")
                    .and_then(Value::as_array)
                    .unwrap_or(&[]),
                line,
                path,
                best,
            );
            path.pop();
        }
    }
    let mut best = None;
    visit(
        tree.as_array().unwrap_or(&[]),
        line,
        &mut Vec::new(),
        &mut best,
    );
    best.map_or_else(|| "-".to_string(), |(_, _, path)| path)
}
struct Reference {
    path: String,
    line: u64,
    enclosing: String,
    text: String,
}
fn format_references(
    name: &str,
    refs: &[Reference],
    outside: usize,
    first: Option<&str>,
    max: usize,
) -> String {
    let mut files: BTreeMap<&str, Vec<&Reference>> = BTreeMap::new();
    for r in refs {
        files.entry(&r.path).or_default().push(r);
    }
    for entries in files.values_mut() {
        entries.sort_by_key(|r| r.line);
    }
    let total = refs.len() + outside;
    if total == 0 {
        return format!("0 references to {name}");
    }
    let mut lines = vec![format!(
        "{total} {} to {name} in {} {}",
        if total == 1 {
            "reference"
        } else {
            "references"
        },
        files.len(),
        if files.len() == 1 { "file" } else { "files" }
    )];
    let mut shown = 0;
    let mut shown_files = 0;
    for (path, entries) in &files {
        if shown_files > 0 && shown + entries.len() > max {
            break;
        }
        lines.push((*path).to_string());
        for r in entries {
            lines.push(format!(
                "  {}  {}  {}",
                r.line,
                r.enclosing,
                r.text.trim().chars().take(160).collect::<String>()
            ));
        }
        shown += entries.len();
        shown_files += 1;
    }
    if shown < refs.len() {
        lines.push(format!(
            "… {} more references in {} files not shown; raise max",
            refs.len() - shown,
            files.len() - shown_files
        ));
    }
    if outside > 0 {
        lines.push(format!(
            "({outside} more in files outside the project: {})",
            first.unwrap_or("unknown")
        ));
    }
    let total_lines = lines.len();
    let mut count = 0;
    let mut used = 0;
    for line in &lines {
        let size = line.chars().count() + usize::from(count > 0);
        if used + size > 20_000 {
            break;
        }
        used += size;
        count += 1;
    }
    if count < total_lines {
        loop {
            let footer = format!("… {} more lines not shown", total_lines - count);
            if used + usize::from(count > 0) + footer.chars().count() <= 20_000 {
                lines.truncate(count);
                lines.push(footer);
                break;
            }
            if count == 0 {
                return footer;
            }
            count -= 1;
            used -= lines.get(count).map_or(0, |s| s.chars().count()) + usize::from(count > 0);
        }
    }
    lines.join("\n")
}
#[allow(clippy::too_many_arguments)]
fn find_in_tree<'a>(
    symbols: &'a [Value],
    path: &mut Vec<&'a str>,
    pattern: &str,
    substring: bool,
    filter: Option<&str>,
    out: &mut Vec<Found>,
    language: Lang,
    encoding: &str,
) {
    for symbol in symbols {
        let Some(name) = symbol.str_at("name") else {
            continue;
        };
        let components: Vec<_> = name.split('/').collect();
        path.extend(components.iter().copied());
        let k = kind(number(symbol.get("kind")));
        let range = symbol
            .get("range")
            .or_else(|| symbol.get("location").and_then(|v| v.get("range")));
        if filter.is_none_or(|f| f == k) && matches_path(path, pattern, substring) {
            let first = number(
                range
                    .and_then(|v| v.get("start"))
                    .and_then(|v| v.get("line")),
            )
            .saturating_add(1);
            let last = number(range.and_then(|v| v.get("end")).and_then(|v| v.get("line")))
                .saturating_add(1);
            let name_line = symbol
                .get("selectionRange")
                .and_then(|v| v.get("start"))
                .and_then(|v| v.get("line"))
                .map_or(first, |v| number(Some(v)).saturating_add(1));
            let span = symbol
                .get("range")
                .and_then(lsp_range)
                .zip(symbol.get("selectionRange").and_then(lsp_range))
                .map(|(range, selection)| SymbolSpan { range, selection });
            out.push(Found {
                path: path.join("/"),
                kind: k,
                first,
                last,
                name_line,
                position: symbol
                    .get("selectionRange")
                    .and_then(|v| v.get("start"))
                    .cloned()
                    .unwrap_or(Value::Null),
                own_name: name.to_string(),
                language,
                encoding: encoding.to_string(),
                span,
            });
        }
        if let Some(children) = symbol.get("children").and_then(Value::as_array) {
            find_in_tree(
                children, path, pattern, substring, filter, out, language, encoding,
            );
        }
        for _ in components {
            path.pop();
        }
    }
}
#[cfg(test)]
fn format_found(path: &str, text: &str, found: &[Found], max: usize, body: bool) -> String {
    render_found(path, text, found, max, body).0
}

struct ShownBody {
    rows: Vec<String>,
    exact: String,
    failed: Option<String>,
}

fn render_found(
    path: &str,
    text: &str,
    found: &[Found],
    max: usize,
    body: bool,
) -> (String, Vec<String>) {
    let render = |with_body: bool| {
        let mut lines = vec![format!(
            "{} {}",
            found.len(),
            if found.len() == 1 { "match" } else { "matches" }
        )];
        let mut bodies = Vec::new();
        let mut spans = Vec::new();
        for item in found.iter().take(max) {
            let label = if item.kind == "impl" && item.path.starts_with("impl ") {
                item.path.clone()
            } else {
                format!("{} {}", item.kind, item.path)
            };
            let (shown_first, shown_last, shown) = if with_body {
                body_of(text, item)
            } else {
                (item.first, item.last, None)
            };
            let range = if shown_first == shown_last {
                shown_first.to_string()
            } else {
                format!("{shown_first}-{shown_last}")
            };
            lines.push(format!("{path}:{} {label} {range}", item.name_line));
            if let Some(shown) = shown {
                if let Some(message) = shown.failed {
                    lines.push(format!("  (no body: {message})"));
                } else {
                    let from = lines.len();
                    lines.push("<<<".into());
                    lines.extend(shown.rows);
                    lines.push(">>>".into());
                    if !shown.exact.is_empty() {
                        spans.push((from, lines.len() - 1));
                        bodies.push(shown.exact);
                    }
                }
            }
        }
        if found.len() > max {
            lines.push(format!(
                "… {} more matches not shown; narrow with path or kind",
                found.len() - max
            ));
        }
        (lines, bodies, spans)
    };
    let (mut lines, mut bodies, mut spans) = render(body);
    if body && lines.join("\n").chars().count() > 20_000 {
        (lines, bodies, spans) = render(false);
        lines.push(
            "bodies left out: the result is over 20,000 characters; narrow the search".into(),
        );
        bodies.clear();
        spans.clear();
    }
    let total = lines.len();
    while lines.join("\n").chars().count() > 19_950 && lines.len() > 1 {
        lines.pop();
    }
    let kept = bodies
        .into_iter()
        .zip(spans)
        .filter(|(_, (_, to))| *to < lines.len())
        .map(|(body, _)| body)
        .collect();
    if lines.len() < total {
        lines.push(format!("… {} more lines not shown", total - lines.len()));
    }
    (lines.join("\n"), kept)
}

fn body_of(text: &str, item: &Found) -> (u64, u64, Option<ShownBody>) {
    if let Some(span) = &item.span {
        match crate::edit::symbol_text(
            text,
            item.language,
            &item.encoding,
            span.range,
            span.selection,
            &item.own_name,
        ) {
            Ok((first, last)) => {
                let rows = crate::edit::line_contents(text);
                let taken = rows
                    .get(first..=last)
                    .map(|slice| slice.to_vec())
                    .unwrap_or_default();
                let exact = crate::edit::line_span(text, first, last)
                    .unwrap_or("")
                    .to_string();
                (
                    first as u64 + 1,
                    last as u64 + 1,
                    Some(ShownBody {
                        rows: taken,
                        exact,
                        failed: None,
                    }),
                )
            }
            Err(message) => (
                item.first,
                item.last,
                Some(ShownBody {
                    rows: Vec::new(),
                    exact: String::new(),
                    failed: Some(message),
                }),
            ),
        }
    } else {
        let start = item.first.saturating_sub(1);
        let taken: Vec<String> = text
            .lines()
            .skip(start as usize)
            .take(item.last.saturating_sub(item.first).saturating_add(1) as usize)
            .map(str::to_owned)
            .collect();
        let exact = usize::try_from(start)
            .ok()
            .zip(usize::try_from(item.last.saturating_sub(1)).ok())
            .and_then(|(s, e)| crate::edit::line_span(text, s, e))
            .unwrap_or("")
            .to_string();
        (
            item.first,
            item.last,
            Some(ShownBody {
                rows: taken,
                exact,
                failed: None,
            }),
        )
    }
}
fn kind(n: u64) -> &'static str {
    match n {
        1 => "file",
        2..=4 => "module",
        5 => "class",
        6 | 9 => "method",
        7 | 8 | 22 => "field",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "impl",
        20 => "key",
        21 => "null",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "typeparameter",
        _ => "unknown",
    }
}
fn number(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Num(n)) if *n >= 0.0 && n.is_finite() => *n as u64,
        _ => 0,
    }
}

// Generic parameters do not distinguish an impl container in a name path.
fn impl_target(name: &str) -> Option<String> {
    let rest = name.strip_prefix("impl")?;
    if !rest.starts_with([' ', '<']) {
        return None;
    }
    let mut depth = 0usize;
    let mut plain = String::new();
    for c in rest.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => (),
        }
    }
    let plain = plain.trim();
    Some(
        plain
            .rsplit_once(" for ")
            .map_or(plain, |(_, t)| t)
            .trim()
            .to_owned(),
    )
}

/// The language as a person names its files.
fn files_word(language: Lang) -> &'static str {
    match language {
        Lang::Rust => "Rust",
        Lang::Go => "Go",
        Lang::TypeScript => "TypeScript/JavaScript",
        Lang::Vue => "Vue",
        Lang::Python => "Python",
        Lang::Cpp => "C/C++",
        Lang::Kotlin => "Kotlin",
        Lang::Swift => "Swift",
        Lang::Php => "PHP",
        Lang::Dart => "Dart",
        Lang::Bash => "Shell",
    }
}

/// The text a rename's edits replace. sourcekit-lsp selects a Swift function's
/// whole signature, `retry(_ value: Int, after: Double)`, and edits only its base name.
fn rename_target(selection: &str, language: Lang) -> &str {
    if language == Lang::Swift && selection.contains('(') {
        let end = selection
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(selection.len());
        &selection[..end]
    } else {
        selection
    }
}

fn matches_path(path: &[&str], pattern: &str, substring: bool) -> bool {
    let anchored = pattern.starts_with('/');
    let parts: Vec<_> = pattern.trim_start_matches('/').split('/').collect();
    if parts.iter().any(|p| p.is_empty())
        || parts.len() > path.len()
        || (anchored && parts.len() != path.len())
    {
        return false;
    }
    // Intelephense names a variable, parameter or property `$name`; `name` names it too,
    // while `$name` names only the variable.
    let same = |name: &str, part: &str| {
        name == part || (!part.starts_with('$') && name.strip_prefix('$') == Some(part))
    };
    let start = path.len() - parts.len();
    parts.iter().enumerate().all(|(i, part)| {
        let Some(name) = path.get(start + i) else {
            return false;
        };
        if i + 1 == parts.len() {
            if substring {
                name.contains(part)
            } else {
                // sourcekit-lsp names a Swift function with its argument labels,
                // `canRetry(attempt:)`; a bare `canRetry` names it too.
                same(name, part)
                    || (!part.contains('(')
                        && name.split_once('(').is_some_and(|(base, _)| base == *part))
            }
        } else {
            same(name, part) || impl_target(name).as_deref() == Some(*part)
        }
    })
}
fn collect_symbols(symbols: &[Value], level: usize, depth: usize, out: &mut Vec<String>) {
    for symbol in symbols {
        let name = symbol.str_at("name").unwrap_or("");
        let k = kind(number(symbol.get("kind")));
        let range = symbol
            .get("range")
            .or_else(|| symbol.get("location").and_then(|v| v.get("range")));
        let first = number(
            range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line")),
        )
        .saturating_add(1);
        let last =
            number(range.and_then(|r| r.get("end")).and_then(|s| s.get("line"))).saturating_add(1);
        let name = if k == "impl" && name.starts_with("impl ") {
            name.to_string()
        } else {
            format!("{k} {name}")
        };
        let children = symbol
            .get("children")
            .and_then(Value::as_array)
            .unwrap_or(&[]);
        let cut = if level >= depth && !children.is_empty() {
            format!(" (+{} inside)", children.len())
        } else {
            String::new()
        };
        let range = if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        };
        out.push(format!(
            "{}{name} {range}{cut}",
            "  ".repeat(level.saturating_sub(1))
        ));
        if level < depth {
            collect_symbols(children, level + 1, depth, out);
        }
    }
}
pub fn format_symbols(
    path: &str,
    lines: usize,
    missing: bool,
    symbols: &Value,
    depth: usize,
    language: Lang,
) -> String {
    let note = if missing {
        format!(
            " \u{b7} no {} found",
            language.markers().first().unwrap_or(&"")
        )
    } else {
        String::new()
    };
    let mut all = vec![format!(
        "{path} \u{b7} {} \u{b7} {lines} lines{note}",
        language.name()
    )];
    collect_symbols(symbols.as_array().unwrap_or(&[]), 1, depth, &mut all);
    let total = all.len();
    let mut count = total;
    let mut size = 0;
    for (i, line) in all.iter().enumerate() {
        size += line.chars().count() + usize::from(i > 0);
        if size > 20_000 {
            count = i;
            break;
        }
    }
    if count < total {
        while count > 0 {
            let used: usize = all
                .iter()
                .take(count)
                .map(|s| s.chars().count())
                .sum::<usize>()
                + count.saturating_sub(1);
            let footer = format!(
                "… {} more lines not shown; call again with a smaller depth",
                total - count
            );
            if used + 1 + footer.chars().count() <= 20_000 {
                all.truncate(count);
                all.push(footer);
                return all.join("\n");
            }
            count -= 1;
        }
        return format!("… {total} more lines not shown; call again with a smaller depth");
    }
    all.join("\n")
}
pub fn probe(file: &str, project: Option<PathBuf>, home: PathBuf) -> Result<(), String> {
    let root = session_root(project)?;
    let file = checked_path(&root, file)?;
    if file.extension().and_then(|x| x.to_str()) != Some("rs") {
        return Err("tocapu symbols: only Rust files in this build".into());
    }
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let (server, _) = server_root(&file, &root, Lang::Rust);
    let client = Client::start(
        &server,
        &home,
        Lang::Rust,
        Instant::now() + Duration::from_secs(45),
        crate::lang::locate(Lang::Rust, &server, &root, &home)?,
        None,
        &AtomicBool::new(false),
    )
    .map_err(|e| e.to_string())?;
    println!(
        "initialize_seconds = {:.3}",
        lock(&client.initialized).as_secs_f64()
    );
    println!("position_encoding = {}", lock(&client.encoding));
    let opened = Instant::now();
    client.open(&file, &text).map_err(|e| e.to_string())?;
    let result = client
        .symbols(&file, Instant::now() + Duration::from_secs(45))
        .map_err(|e| e.to_string())?;
    println!(
        "document_symbol_seconds = {:.3}",
        opened.elapsed().as_secs_f64()
    );
    println!(
        "top_level_symbols = {}",
        result.as_array().map_or(0, |a| a.len())
    );
    let end = client.spawned + Duration::from_secs(120);
    let mut seen = false;
    while Instant::now() < end {
        if lock(&client.state).quiescent {
            seen = true;
            break;
        }
        if !client.alive() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if seen {
        println!(
            "quiescent_seconds = {:.3}",
            client.spawned.elapsed().as_secs_f64()
        );
    } else {
        println!("quiescent_seconds = not seen");
    }
    println!(
        "server_requests = {}",
        lock(&client.state)
            .requests
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "exit_code = {}",
        client
            .stop()
            .map_or_else(|| "unavailable".into(), |n| n.to_string())
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn startup_message_and_kotlin_constructor() {
        use super::*;
        assert_eq!(
            starting_message(Lang::Kotlin, Duration::from_secs(12)),
            "kotlin-lsp is starting (12 s); call again"
        );
        let tree = crate::json::parse(r#"[{"name":"Foo","kind":5,"children":[{"name":"Foo","kind":9},{"name":"arg","kind":13}]}]"#).unwrap();
        let normalized = normalize_symbols(tree, Lang::Kotlin);
        let children = normalized.as_array().unwrap()[0]
            .get("children")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].str_at("name"), Some("arg"));
    }
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn parse(s: &str) -> Value {
        crate::json::parse(s).unwrap()
    }

    #[test]
    fn tsserver_answer_shape() {
        let answer = parse(
            r#"{"body":[{"start":{"line":7,"offset":3},"text":"bad","code":2322,"category":"error"},{"start":{"line":1,"offset":1},"text":"hint","code":6133,"category":"suggestion"}]}"#,
        );
        let items = tsserver_items(&answer).unwrap();
        assert_eq!(new_errors(&[], &items, None).len(), 1);
        assert!(
            format_edit_diagnostics(Lang::TypeScript, Some(&[]), Some(&items), None)
                .contains("  7: bad")
        );
        assert!(tsserver_items(&parse(r#"{"body":null}"#)).is_none());
    }

    #[test]
    fn edit_diagnostics_multiset_and_format() {
        let error = |line: usize| {
            parse(&format!(
                r#"{{"severity":1,"code":"E1","message":"broken\nmore","range":{{"start":{{"line":{line}}}}}}}"#
            ))
        };
        let warning = parse(r#"{"severity":2,"message":"warning"}"#);
        let before = vec![error(1), warning.clone()];
        let after = vec![error(4), error(5), warning];
        assert_eq!(new_errors(&before, &after, None).len(), 1);
        let picked = new_errors(&before, &after, Some((4, 4)));
        assert_eq!(picked[0].get("range"), error(4).get("range"));
        let none = format_edit_diagnostics(Lang::Go, Some(&before), Some(&before), None);
        assert!(none.contains("no new errors") && none.contains("1 warnings"));
        let one = format_edit_diagnostics(Lang::Go, Some(&before), Some(&after), None);
        assert!(one.contains("1 new error") && one.contains("  6: broken"));
        let many = vec![error(0); 12];
        let output = format_edit_diagnostics(Lang::Rust, Some(&[]), Some(&many), None);
        assert!(output.contains("12 new errors") && output.contains("  … 2 more"));
        assert!(
            format_edit_diagnostics(Lang::Go, None, None, None).contains("diagnostics skipped")
        );
        assert!(
            format_edit_diagnostics(Lang::Go, Some(&[]), None, None)
                .contains("diagnostics not ready")
        );
        assert_eq!(
            format_edit_diagnostics(Lang::Go, Some(&[]), Some(&[]), None),
            format!("no new errors ({})", Lang::Go.display())
        );
    }

    #[test]
    fn directory_merge_and_limits() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = root.join("src");
        let a = dir.join("a.rs");
        let b = dir.join("b.rs");
        let other = root.join("else.rs");
        let outside = root.parent().unwrap().join("outside.rs");
        let locations: Vec<_> = [&b, &a, &other, &outside, &dir.join("x.txt")]
            .iter()
            .map(|p| {
                crate::lsp::obj(vec![(
                    "location",
                    crate::lsp::obj(vec![("uri", crate::lsp::s(&crate::lsp::uri(p)))]),
                )])
            })
            .collect();
        let workspace = Value::Arr(locations.clone());
        let tree =
            parse(r#"[{"name":"foo","kind":12,"range":{"start":{"line":0},"end":{"line":0}}}]"#);
        let mut trees = BTreeMap::new();
        trees.insert(
            a.clone(),
            Some((tree.clone(), "fn foo() {}".into(), "utf-16".into())),
        );
        trees.insert(
            b.clone(),
            Some((tree, "fn foo() {}".into(), "utf-16".into())),
        );
        let output = format_directory(root, &dir, &workspace, &trees, "foo", false, None, 1, true);
        assert!(output.starts_with("2 matches\nsrc/a.rs:1 function foo 1\n<<<"));
        assert!(output.contains("… 1 more matches not shown"));
        trees.insert(b, None);
        let output = format_directory(
            root,
            &dir,
            &Value::Arr(vec![locations[0].clone(); 128]),
            &trees,
            "foo",
            false,
            None,
            20,
            false,
        );
        assert!(output.contains("1 files could not be read from the server"));
        assert!(output.ends_with("the server's limit was reached; narrow with path"));
    }

    #[test]
    fn diagnostic_rendering() {
        use crate::lsp::Flycheck;
        assert_eq!(character_column("aé𝄞z", 7, "utf-8"), 4);
        assert_eq!(character_column("aé𝄞z", 4, "utf-16"), 4);
        assert_eq!(character_column("aé𝄞z", 999, "utf-8"), 5);
        let error = parse(
            r#"{"range":{"start":{"line":1,"character":0}},"severity":1,"message":"bad\nmore","code":"E0308"}"#,
        );
        let warning = parse(
            r#"{"range":{"start":{"line":0,"character":7}},"severity":2,"message":"warning","code":42}"#,
        );
        let hint =
            parse(r#"{"range":{"start":{"line":0,"character":0}},"severity":3,"message":"hint"}"#);
        let output = format_diagnostics(
            "a.rs",
            "aé𝄞z\nx",
            "utf-8",
            &[error.clone(), warning.clone(), hint],
            std::slice::from_ref(&error),
            false,
            &diagnostic_label(Lang::Rust, Flycheck::Finished),
        );
        assert_eq!(
            output,
            "a.rs: 1 error, 1 warning (rust-analyzer; cargo check finished)\n  W 1:4 warning [42]\n  E 2:1 bad [E0308]"
        );
        let output = format_diagnostics(
            "a.rs",
            "",
            "utf-16",
            &[warning, error],
            &[],
            true,
            &diagnostic_label(Lang::Rust, Flycheck::Running),
        );
        assert!(output.starts_with("a.rs: 1 error (rust-analyzer; cargo check still running)"));
        assert_eq!(
            format_diagnostics(
                "a.rs",
                "",
                "utf-16",
                &[],
                &[],
                false,
                &diagnostic_label(Lang::Rust, Flycheck::NotRun),
            ),
            "a.rs: no errors or warnings (rust-analyzer; cargo check not run)"
        );
        assert!(
            format_diagnostics(
                "a.rs",
                "",
                "utf-16",
                &[],
                &[],
                true,
                &diagnostic_label(Lang::Rust, Flycheck::NotRun),
            )
            .contains("no errors (")
        );
        let many: Vec<_> = (0..201).map(|n| parse(&format!(r#"{{"range":{{"start":{{"line":{n},"character":0}}}},"severity":1,"message":"bad"}}"#))).collect();
        assert!(
            format_diagnostics(
                "a",
                "",
                "utf-8",
                &many,
                &[],
                false,
                &diagnostic_label(Lang::Rust, Flycheck::NotRun),
            )
            .ends_with("… 1 more not shown")
        );
    }

    #[test]
    fn diagnostic_source_decision() {
        assert_eq!(
            choose_diagnostics(PullAttempt::Full, true, 0, 0, true),
            DiagChoice::UsePull
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Full, false, 3, 9, false),
            DiagChoice::UsePull
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::MethodNotFound, true, 1, 1, false),
            DiagChoice::WaitForPush
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::MethodNotFound, true, 0, 0, true),
            DiagChoice::NotReady
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Failed, true, 1, 2, false),
            DiagChoice::UseStored
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Failed, true, 5, 4, false),
            DiagChoice::WaitForPush
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Timeout, true, 4, 4, true),
            DiagChoice::NotReady
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Timeout, true, 4, 4, false),
            DiagChoice::WaitForPush
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::MethodNotFound, false, 0, 0, false),
            DiagChoice::UseStored
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Timeout, false, 2, 5, true),
            DiagChoice::UseStored
        );
        assert_eq!(
            choose_diagnostics(PullAttempt::Failed, false, 2, 2, true),
            DiagChoice::UseStored
        );
    }

    #[test]
    fn diagnostic_header_other_server() {
        let mut items = vec![parse(
            r#"{"range":{"start":{"line":0,"character":0}},"severity":1,"message":"e"}"#,
        )];
        for n in 1..=3 {
            items.push(parse(&format!(
                r#"{{"range":{{"start":{{"line":{n},"character":0}}}},"severity":2,"message":"w{n}"}}"#
            )));
        }
        let output = format_diagnostics(
            "pkg/core.py",
            "a\nb\nc\nd",
            "utf-16",
            &[],
            &items,
            false,
            "basedpyright",
        );
        assert!(output.starts_with("pkg/core.py: 1 error, 3 warnings (basedpyright)\n"));
        assert_eq!(
            format_diagnostics("pkg/core.py", "", "utf-16", &[], &[], false, "basedpyright",),
            "pkg/core.py: no errors or warnings (basedpyright)"
        );
    }

    #[test]
    fn diagnostic_numeric_code() {
        let item = parse(
            r#"{"range":{"start":{"line":0,"character":0}},"severity":1,"message":"type","code":2322}"#,
        );
        assert_eq!(
            format_diagnostics(
                "a.ts",
                "x",
                "utf-16",
                &[item],
                &[],
                false,
                "typescript-language-server",
            ),
            "a.ts: 1 error, 0 warnings (typescript-language-server)\n  E 1:1 type [2322]"
        );
    }

    #[test]
    fn swift_rename_targets_the_base_name() {
        assert_eq!(
            rename_target("retry(_ value: String?, nowEpoch: UInt64)", Lang::Swift),
            "retry"
        );
        assert_eq!(rename_target("reset()", Lang::Swift), "reset");
        assert_eq!(rename_target("count", Lang::Swift), "count");
        assert_eq!(rename_target("operator()", Lang::Cpp), "operator()");
    }

    #[test]
    fn php_tree_lookup_and_locations() {
        let tree = parse(
            r#"[{"name":"Ns\\Sub","kind":3,"children":[{"name":"Foo","kind":5,"children":[{"name":"bar","kind":6},{"name":"$x","kind":13}]},{"name":"Qux","kind":11}]}]"#,
        );
        let tree = tree.as_array().unwrap();
        let (found, siblings, above) =
            php_locate(tree, &mut Vec::new(), r"Ns\Sub/Foo/bar").unwrap();
        assert_eq!(found.str_at("name"), Some("bar"));
        assert_eq!(siblings.len(), 2);
        assert_eq!(above, [r"Ns\Sub", "Foo"]);
        let (found, siblings, above) = php_locate(tree, &mut Vec::new(), r"Ns\Sub/Foo/$x").unwrap();
        assert_eq!(found.str_at("name"), Some("$x"));
        assert_eq!(siblings.len(), 2);
        assert_eq!(above, [r"Ns\Sub", "Foo"]);
        let (_, siblings, above) = php_locate(tree, &mut Vec::new(), r"Ns\Sub/Qux").unwrap();
        assert_eq!(siblings.len(), 2);
        assert_eq!(above, [r"Ns\Sub"]);
        let (_, siblings, above) = php_locate(tree, &mut Vec::new(), r"Ns\Sub").unwrap();
        assert_eq!(siblings.len(), 1);
        assert!(above.is_empty());
        assert!(php_locate(tree, &mut Vec::new(), r"Ns\Sub/Bar").is_none());
        assert!(php_locate(tree, &mut Vec::new(), "Ns").is_none());
        let class = php_find_class(tree, &|s| s.str_at("name") == Some("Qux")).unwrap();
        assert_eq!(number(class.get("kind")), 11);
        assert!(php_find_class(tree, &|s| s.str_at("name") == Some("bar")).is_none());
        assert!(php_find_class(tree, &|s| s.str_at("name") == Some("Nope")).is_none());
        let one = parse(
            r#"{"uri":"file:///p/src/A.php","range":{"start":{"line":1,"character":2},"end":{"line":1,"character":5}}}"#,
        );
        assert_eq!(php_locations(&one).len(), 1);
        let many = parse(
            r#"[{"uri":"file:///p/src/A.php","range":{"start":{"line":1,"character":2},"end":{"line":1,"character":5}}}]"#,
        );
        assert_eq!(php_locations(&many).len(), 1);
        assert!(php_locations(&Value::Null).is_empty());
        assert!(php_locations(&parse(r#"{"uri":"mailto:x"}"#)).is_empty());
        let range = lsp_range(&range_value(crate::edit::Range {
            start: crate::edit::Position {
                line: 3,
                character: 4,
            },
            end: crate::edit::Position {
                line: 3,
                character: 9,
            },
        }))
        .unwrap();
        assert_eq!(
            range,
            crate::edit::Range {
                start: crate::edit::Position {
                    line: 3,
                    character: 4
                },
                end: crate::edit::Position {
                    line: 3,
                    character: 9
                },
            }
        );
        let a = crate::edit::Range {
            start: crate::edit::Position {
                line: 1,
                character: 0,
            },
            end: crate::edit::Position {
                line: 1,
                character: 5,
            },
        };
        let b = crate::edit::Range {
            start: crate::edit::Position {
                line: 1,
                character: 5,
            },
            end: crate::edit::Position {
                line: 2,
                character: 0,
            },
        };
        let c = crate::edit::Range {
            start: crate::edit::Position {
                line: 2,
                character: 1,
            },
            end: crate::edit::Position {
                line: 2,
                character: 4,
            },
        };
        assert!(php_overlaps(a, b) && php_overlaps(b, a));
        assert!(!php_overlaps(a, c) && !php_overlaps(c, a));
    }

    #[test]
    fn name_path_patterns() {
        assert!(matches_path(
            &["outer", "impl<T> Trait for Foo<T>", "hi"],
            "Foo/hi",
            false
        ));
        assert!(matches_path(
            &["outer", "impl Foo", "hello"],
            "Foo/ell",
            true
        ));
        assert!(!matches_path(&["outer", "Foo", "hi"], "/Foo/hi", false));
        assert!(matches_path(&["Foo", "hi"], "/Foo/hi", false));
        assert!(!matches_path(&["impl Foo"], "Foo", false));
        assert!(matches_path(&["Foo"], "Foo", false));
        let swift = ["LoaderRules", "canRetry(attempt:)"];
        assert!(matches_path(&swift, "canRetry", false));
        assert!(matches_path(&swift, "LoaderRules/canRetry", false));
        assert!(matches_path(&swift, "canRetry(attempt:)", false));
        assert!(!matches_path(&swift, "canRetry(other:)", false));
        assert!(!matches_path(&swift, "can", false));
        // Intelephense names a property `$punctuation`; either spelling finds it.
        let php = ["Sample", "Greeting", "$punctuation"];
        assert!(matches_path(&php, "$punctuation", false));
        assert!(matches_path(&php, "punctuation", false));
        assert!(matches_path(&php, "Greeting/punctuation", false));
        assert!(matches_path(&php, "/Sample/Greeting/$punctuation", false));
        assert!(!matches_path(&php, "Greeting", false));
        let method = ["Sample", "Greeting", "punctuation"];
        assert!(matches_path(&method, "punctuation", false));
        assert!(!matches_path(&method, "$punctuation", false));
    }

    #[test]
    fn find_output_limits() {
        let tree = parse(
            r#"[{"name":"foo","kind":12,"range":{"start":{"line":0},"end":{"line":0}},"selectionRange":{"start":{"line":0}}}]"#,
        );
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap(),
            &mut Vec::new(),
            "foo",
            false,
            None,
            &mut found,
            Lang::Rust,
            "utf-16",
        );
        assert_eq!(
            format_found("a.rs", "fn foo() {}", &found, 20, true),
            "1 match\na.rs:1 function foo 1\n<<<\nfn foo() {}\n>>>"
        );
        let large = "x".repeat(20_001);
        assert!(format_found("a.rs", &large, &found, 20, true).contains("bodies left out:"));
    }

    #[test]
    fn find_symbol_body_uses_symbol_text() {
        let text = "/// doc\nfn foo() {}\n";
        let tree = parse(
            r#"[{"name":"foo","kind":12,"range":{"start":{"line":1,"character":0},"end":{"line":1,"character":11}},"selectionRange":{"start":{"line":1,"character":3},"end":{"line":1,"character":6}}}]"#,
        );
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap(),
            &mut Vec::new(),
            "foo",
            false,
            None,
            &mut found,
            Lang::Rust,
            "utf-8",
        );
        assert_eq!(
            format_found("a.rs", text, &found, 20, true),
            "1 match\na.rs:2 function foo 1-2\n<<<\n/// doc\nfn foo() {}\n>>>"
        );
        assert_eq!(
            format_found("a.rs", text, &found, 20, false),
            "1 match\na.rs:2 function foo 2"
        );
        let outside = parse(
            r#"[{"name":"foo","kind":12,"range":{"start":{"line":1,"character":0},"end":{"line":1,"character":11}},"selectionRange":{"start":{"line":0,"character":0},"end":{"line":0,"character":3}}}]"#,
        );
        found.clear();
        find_in_tree(
            outside.as_array().unwrap(),
            &mut Vec::new(),
            "foo",
            false,
            None,
            &mut found,
            Lang::Rust,
            "utf-8",
        );
        assert_eq!(
            format_found("a.rs", text, &found, 20, true),
            "1 match\na.rs:1 function foo 2\n  (no body: the language server and the file disagree about foo; nothing was changed)"
        );
    }

    #[test]
    fn symbol_nesting_depth_and_impl() {
        let symbols = parse(
            r#"[{"name":"outer","kind":2,"range":{"start":{"line":0},"end":{"line":10}},"children":[{"name":"impl Foo","kind":19,"range":{"start":{"line":2},"end":{"line":8}},"children":[{"name":"one","kind":12,"range":{"start":{"line":4},"end":{"line":4}}},{"name":"two","kind":12,"range":{"start":{"line":5},"end":{"line":5}}}]}]}]"#,
        );
        assert_eq!(
            format_symbols("a.rs", 11, false, &symbols, 3, Lang::Rust),
            "a.rs · rust · 11 lines\nmodule outer 1-11\n  impl Foo 3-9\n    function one 5\n    function two 6"
        );
        assert_eq!(
            format_symbols("a.rs", 11, false, &symbols, 2, Lang::Rust),
            "a.rs · rust · 11 lines\nmodule outer 1-11\n  impl Foo 3-9 (+2 inside)"
        );
    }

    #[test]
    fn flat_symbol_information() {
        let symbols = parse(
            r#"[{"name":"foo","kind":12,"location":{"uri":"file:///a.rs","range":{"start":{"line":1},"end":{"line":1}}}},{"name":"Bar","kind":23,"location":{"range":{"start":{"line":2},"end":{"line":4}}}}]"#,
        );
        assert_eq!(
            format_symbols("a.rs", 5, true, &symbols, 2, Lang::Rust),
            "a.rs · rust · 5 lines · no Cargo.toml found\nfunction foo 2\nstruct Bar 3-5"
        );
    }

    #[test]
    fn symbol_output_ceiling() {
        let symbol = parse(
            r#"{"name":"abcdefghijklmnopqrstuvwxyz","kind":12,"range":{"start":{"line":0},"end":{"line":0}}}"#,
        );
        let result = format_symbols(
            "a.rs",
            1,
            false,
            &Value::Arr(vec![symbol; 1000]),
            2,
            Lang::Rust,
        );
        assert!(result.chars().count() <= 20_000);
        let lines: Vec<_> = result.lines().collect();
        let omitted = 1001 - (lines.len() - 1);
        assert_eq!(
            lines.last().unwrap(),
            &format!("… {omitted} more lines not shown; call again with a smaller depth")
        );
        assert!(omitted > 0);
    }

    #[test]
    fn symbol_kind_table() {
        for (n, expected) in [
            (12, "function"),
            (6, "method"),
            (9, "method"),
            (5, "class"),
            (23, "struct"),
            (10, "enum"),
            (11, "interface"),
            (14, "constant"),
            (13, "variable"),
            (7, "field"),
            (8, "field"),
            (22, "field"),
            (2, "module"),
            (3, "module"),
            (4, "module"),
            (25, "operator"),
        ] {
            assert_eq!(kind(n), expected, "kind {n}");
        }
    }

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-tmp")
                .join(format!(
                    "{}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            std::fs::create_dir_all(&p).unwrap();
            Self(canonical(&p).unwrap())
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn project_files_are_read_as_regular_files_below_the_root() {
        let t = Temp::new();
        let root = t.0.join("project");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("lib/a.php"), "<?php echo 1;").unwrap();
        std::fs::write(outside.join("secret.php"), "<?php echo 2;").unwrap();
        assert_eq!(
            project_text(&root, &root.join("lib/a.php")).unwrap(),
            "<?php echo 1;"
        );
        // Through `..` it is the same file.
        assert!(project_text(&root, &root.join("lib/../lib/a.php")).is_ok());
        // Outside the root, a folder, and a file that is not UTF-8.
        let err = |p: &Path| project_text(&root, p).unwrap_err();
        assert!(err(&outside.join("secret.php")).contains("outside the project root"));
        assert!(err(&root.join("lib")).contains("not a regular file"));
        std::fs::write(root.join("lib/binary.php"), [0xff, 0xfe, b'a']).unwrap();
        assert!(err(&root.join("lib/binary.php")).contains("cannot be read"));
        // A file past the limit is refused before anything of it is read.
        let big = root.join("lib/big.php");
        std::fs::write(&big, vec![b'a'; READ_LIMIT as usize + 1]).unwrap();
        assert!(err(&big).contains("larger than 8 MB"));
        std::fs::write(&big, "small again").unwrap();
        assert_eq!(project_text(&root, &big).unwrap(), "small again");
        // A link is not read, wherever it points: to a file of the project, to one outside,
        // or to nothing. Neither is a link to a folder.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("lib/a.php"), root.join("lib/link.php")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.php"), root.join("lib/escape.php"))
                .unwrap();
            std::os::unix::fs::symlink(root.join("lib/gone.php"), root.join("lib/dangling.php"))
                .unwrap();
            std::os::unix::fs::symlink(&outside, root.join("lib/elsewhere")).unwrap();
            for name in ["link.php", "escape.php", "dangling.php", "elsewhere"] {
                let why = err(&root.join("lib").join(name));
                assert!(why.contains("nothing was read"), "{name}: {why}");
                assert!(!why.contains("<?php"), "{name}: {why}");
            }
        }
        // A root reached through a link is the same root.
        #[cfg(unix)]
        {
            let link = t.0.join("project-link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert!(project_text(&link, &link.join("lib/a.php")).is_ok());
        }
    }

    #[test]
    fn the_declaration_is_not_a_reference() {
        let location = |file: &Path, range: &str| {
            parse(&format!(
                r#"{{"uri":"{}","range":{range}}}"#,
                crate::lsp::uri(file)
            ))
        };
        let selection = crate::edit::Range {
            start: crate::edit::Position {
                line: 3,
                character: 12,
            },
            end: crate::edit::Position {
                line: 3,
                character: 15,
            },
        };
        let file = Path::new("/p/a.php");
        // The name in `class Foo`: the declaration.
        assert!(is_declaration(
            &location(
                file,
                r#"{"start":{"line":3,"character":12},"end":{"line":3,"character":15}}"#
            ),
            file,
            selection
        ));
        // A range around it (the whole `class Foo {}`) is the declaration too.
        assert!(is_declaration(
            &location(
                file,
                r#"{"start":{"line":3,"character":0},"end":{"line":9,"character":1}}"#
            ),
            file,
            selection
        ));
        // A use in the same file, or the same lines in another file, is a reference.
        assert!(!is_declaration(
            &location(
                file,
                r#"{"start":{"line":0,"character":7},"end":{"line":0,"character":10}}"#
            ),
            file,
            selection
        ));
        assert!(!is_declaration(
            &location(
                Path::new("/p/b.php"),
                r#"{"start":{"line":3,"character":12},"end":{"line":3,"character":15}}"#
            ),
            file,
            selection
        ));
    }

    #[test]
    fn leftover_names_after_a_rename() {
        assert!(has_word(
            "  .animation(Animation.reducedFade, value: x)",
            "Animation",
            false
        ));
        assert!(has_word("// Animation, Theme", "Theme", false));
        assert!(has_word("FooFoo Foo", "Foo", false));
        assert!(!has_word("AnimationZz Animation_", "Animation", false));
        assert!(!has_word("ThemeX", "Theme", false));
        assert!(!has_word("", "Animation", false));
        // Names are spelled without case in PHP only.
        assert!(!has_word("// uses oldname", "OldName", false));
        assert!(has_word("// uses OldName", "oldname", true));
        assert!(has_word("$foo->Bar()", "bar", true));
        assert!(!has_word("Foobar", "Foo", true));
        assert!(has_word("Ünlü Ünlü", "Ünlü", true));

        let t = Temp::new();
        std::fs::create_dir_all(t.0.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(t.0.join("src")).unwrap();
        std::fs::write(
            t.0.join("a.swift"),
            "// uses OldName
let a = 1
let b = OldName
",
        )
        .unwrap();
        std::fs::write(
            t.0.join("b.swift"),
            "let c = OldNameTwo
",
        )
        .unwrap();
        std::fs::write(t.0.join("c.txt"), "OldName\n").unwrap();
        std::fs::write(t.0.join("node_modules/x/d.swift"), "OldName\n").unwrap();
        std::fs::write(t.0.join("src/e.swift"), "/* OldName */\n").unwrap();
        std::fs::write(t.0.join("src/f.php"), "<?php // oldname\n").unwrap();
        std::fs::create_dir_all(t.0.join("config")).unwrap();
        std::fs::create_dir_all(t.0.join("templates")).unwrap();
        std::fs::create_dir_all(t.0.join("docs")).unwrap();
        std::fs::create_dir_all(t.0.join("var/cache")).unwrap();
        std::fs::write(t.0.join("config/services.yml"), "AppBundle\\OldName:\n").unwrap();
        std::fs::write(t.0.join("templates/x.twig"), "{{ OldName }}\n").unwrap();
        std::fs::write(t.0.join("docs/OldName.md"), "OldName\n").unwrap();
        std::fs::write(t.0.join("var/cache/c.php"), "OldName\n").unwrap();
        std::fs::write(t.0.join("composer.json"), "{}").unwrap();
        std::fs::write(
            t.0.join("src/big.yml"),
            format!("{}\n", "a".repeat(8_000_001)),
        )
        .unwrap();
        assert_eq!(
            leftover_lines(&t.0, Lang::Swift, "OldName"),
            [
                ("a.swift".to_owned(), 1),
                ("a.swift".to_owned(), 3),
                ("src/e.swift".to_owned(), 1)
            ]
        );
        assert!(leftover_lines(&t.0, Lang::Swift, "OldNameTwo").len() == 1);
        assert!(leftover_lines(&t.0, Lang::Go, "OldName").is_empty());
        // PHP: the templates and configuration files too, without case.
        assert_eq!(
            leftover_lines(&t.0, Lang::Php, "oldName"),
            [
                ("config/services.yml".to_owned(), 1),
                ("src/f.php".to_owned(), 1),
                ("templates/x.twig".to_owned(), 1)
            ]
        );
        assert!(leftover_lines(&t.0, Lang::Php, "Nothing").is_empty());
        assert_eq!(
            format_leftovers(
                Lang::Swift,
                &leftover_lines(&t.0, Lang::Swift, "Nothing"),
                false
            ),
            "no line that was searched still holds the old name as a whole word"
        );
        let note = format_leftovers(
            Lang::Php,
            &leftover_lines(&t.0, Lang::Php, "oldName"),
            false,
        );
        assert_eq!(
            note,
            "old name still in 3 lines (comments, strings, YAML/XML/Twig/Neon configuration, or uses the server did not see): config/services.yml:1 · src/f.php:1 · templates/x.twig:1"
        );
        let many: Vec<(String, u64)> = (0..12).map(|i| ("a.swift".to_owned(), i)).collect();
        assert!(format_leftovers(Lang::Go, &many, false).ends_with("a.swift:9 · and 2 more"));
    }

    #[test]
    fn other_class_likes_of_a_file() {
        let tree = parse(
            r#"[{"name":"App","kind":3,"children":[{"name":"Foo","kind":5},{"name":"Bar","kind":11,"children":[{"name":"BAZ","kind":14}]},{"name":"Helper","kind":2},{"name":"E","kind":10},{"name":"PARSER","kind":14}]}]"#,
        );
        // Through namespaces, not inside another class-like; the renamed one is left out,
        // with or without case.
        assert_eq!(
            other_class_likes(tree.as_array().unwrap(), "foo"),
            vec!["Bar", "Helper", "E"]
        );
        assert_eq!(
            other_class_likes(tree.as_array().unwrap(), "Bar"),
            vec!["Foo", "Helper", "E"]
        );
        assert!(other_class_likes(&[], "Foo").is_empty());
    }

    #[test]
    fn scan_finds_possible_uses_and_file_names() {
        let t = Temp::new();
        std::fs::create_dir_all(t.0.join("src")).unwrap();
        std::fs::create_dir_all(t.0.join("var")).unwrap();
        std::fs::create_dir_all(t.0.join("templates")).unwrap();
        // A use of a method whose type the server could not know, a comment, a string.
        std::fs::write(
            t.0.join("src/a.php"),
            "<?php\n$x = $this->getParser();\n$x->parse($data);\n// parse is gone\n$s = 'parse';\n",
        )
        .unwrap();
        // A use the server resolved, which a rename edited: here, the new name.
        std::fs::write(t.0.join("src/b.php"), "<?php\n$y->parseZz(1);\n").unwrap();
        // A template and composer.json with the old class name and its file name.
        std::fs::write(t.0.join("templates/x.twig"), "{{ UserResponse }}\n").unwrap();
        std::fs::write(
            t.0.join("composer.json"),
            "{\"autoload\": {\"classmap\": [\"src/Http/UserResponse.php\"]}}\n",
        )
        .unwrap();
        // A require in PHP code: both the class name and its file name.
        std::fs::write(
            t.0.join("src/c.php"),
            "<?php\nrequire __DIR__ . '/UserResponse.php';\n",
        )
        .unwrap();
        // Skipped folders and other file types.
        std::fs::create_dir_all(t.0.join("var/cache")).unwrap();
        std::fs::write(t.0.join("var/cache/d.php"), "<?php $x->parse(1);\n").unwrap();
        std::fs::write(t.0.join("notes.txt"), "UserResponse.php\n").unwrap();

        let scan = scan_names(&t.0, Lang::Php, "parse", Some("method"), None);
        assert_eq!(
            scan.uses
                .iter()
                .map(|u| (u.rel.as_str(), u.line))
                .collect::<Vec<_>>(),
            vec![("src/a.php", 3)]
        );
        assert_eq!(scan.uses[0].text, "$x->parse($data);");
        let text = std::fs::read_to_string(t.0.join("src/a.php")).unwrap();
        assert!(text[scan.uses[0].bytes[0]..].starts_with("parse("));
        // The comment and the string are the other remaining names; the use is not.
        assert_eq!(
            scan.leftovers,
            vec![("src/a.php".to_owned(), 4), ("src/a.php".to_owned(), 5)]
        );
        assert!(scan.file_lines.is_empty());

        // Without a member to look for, every line with the name is a remaining name.
        let scan = scan_names(&t.0, Lang::Php, "parse", None, None);
        assert!(scan.uses.is_empty());
        assert_eq!(scan.leftovers.len(), 3);
        assert_eq!(leftover_lines(&t.0, Lang::Php, "parse").len(), 3);

        // The old file name of a renamed class-like, before the other remaining names.
        let scan = scan_names(
            &t.0,
            Lang::Php,
            "UserResponse",
            Some("method"),
            Some("UserResponse.php"),
        );
        assert_eq!(
            scan.file_lines,
            vec![
                ("composer.json".to_owned(), 1),
                ("notes.txt".to_owned(), 1),
                ("src/c.php".to_owned(), 2)
            ]
        );
        // The require line holds the file name only: not among the other remaining names.
        assert_eq!(scan.leftovers, vec![("templates/x.twig".to_owned(), 1)]);
        // No member of that name: nothing to ask the server about.
        assert!(scan.uses.is_empty());
    }

    #[test]
    fn notes_for_possible_uses_and_file_names() {
        let uses = vec![
            (
                "src/A.php".to_owned(),
                216u64,
                "$parser->parse($x);".to_owned(),
            ),
            ("src/B.php".to_owned(), 7u64, "Foo::parse(1);".to_owned()),
        ];
        assert_eq!(
            format_possible_uses(&uses),
            "possible uses left, the type is unknown (2 lines, not edited):\n  src/A.php:216  $parser->parse($x);\n  src/B.php:7  Foo::parse(1);"
        );
        assert_eq!(
            format_possible_uses(&uses[..1]),
            "possible uses left, the type is unknown (1 line, not edited):\n  src/A.php:216  $parser->parse($x);"
        );
        let many: Vec<(String, u64, String)> = (0..25)
            .map(|i| ("a.php".to_owned(), i, "$x->parse();".to_owned()))
            .collect();
        let note = format_possible_uses(&many);
        assert!(
            note.ends_with("\n  a.php:19  $x->parse();\n  and 5 more"),
            "{note}"
        );
        assert_eq!(note.lines().count(), USES_LISTED + 2);

        assert_eq!(
            format_file_lines(
                "Old.php",
                &[("a.php".to_owned(), 12u64), ("composer.json".to_owned(), 3)]
            ),
            "Old.php is still written in 2 lines (require, include, classmap, YAML, XML; not changed): a.php:12 · composer.json:3"
        );
        // A remaining-names line after lines listed apart says so.
        assert_eq!(
            format_leftovers(Lang::Php, &[], true),
            "no other line that was searched still holds the old name as a whole word"
        );
        assert_eq!(
            format_leftovers(Lang::Php, &[("a.php".to_owned(), 1)], true),
            "old name still in 1 lines (comments, strings, YAML/XML/Twig/Neon configuration, or uses the server did not see): a.php:1"
        );
    }

    #[test]
    fn seen_state_follows_the_file() {
        let t = Temp::new();
        let from = t.0.join("Old.php");
        let to = t.0.join("New.php");
        let old_text = "<?php\nclass Old\n{\n    public function parse($x)\n    {\n        return $x;\n    }\n}\n";
        let new_text = "<?php\nclass New\n{\n    public function parseZz($x)\n    {\n        return $x;\n    }\n}\n";
        // The tree of the new file as the server gives it.
        let tree = normalize_symbols(
            parse(
                r#"[{"name":"New","kind":5,"range":{"start":{"line":1,"character":0},"end":{"line":7,"character":1}},"selectionRange":{"start":{"line":1,"character":6},"end":{"line":1,"character":9}},"children":[{"name":"parseZz","kind":6,"range":{"start":{"line":3,"character":4},"end":{"line":6,"character":5}},"selectionRange":{"start":{"line":3,"character":20},"end":{"line":3,"character":28}}}]}]"#,
            ),
            Lang::Php,
        );
        let seen = Mutex::new(SeenSet::default());
        // The class and the method were read under the old name.
        {
            let mut seen = lock(&seen);
            seen.note(&from, crate::edit::line_span(old_text, 1, 7).unwrap());
            seen.note(&from, crate::edit::line_span(old_text, 3, 6).unwrap());
            seen.note(&from, "something else");
        }
        assert_eq!(
            move_seen(
                &seen,
                &from,
                &to,
                old_text,
                new_text,
                tree.as_array().unwrap(),
                Lang::Php,
                "utf-16"
            ),
            2
        );
        {
            let seen = lock(&seen);
            assert!(seen.contains_symbol(&to, crate::edit::line_span(new_text, 1, 7).unwrap()));
            assert!(seen.contains_symbol(&to, crate::edit::line_span(new_text, 3, 6).unwrap()));
            // What was not read is not read now, and the old path keeps nothing.
            assert!(!seen.contains_symbol(&to, "something else"));
            assert!(!seen.contains_symbol(&from, crate::edit::line_span(old_text, 1, 7).unwrap()));
            assert_eq!(seen.hashes.len(), 3);
        }
    }

    #[test]
    fn undo_puts_the_file_name_back() {
        let t = Temp::new();
        let from = t.0.join("Old.php");
        let to = t.0.join("New.php");
        let a = t.0.join("a.php");
        std::fs::write(&a, "<?php new Old();\n").unwrap();
        std::fs::write(&from, "<?php class Old {}\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let old_a = std::fs::read_to_string(&a).unwrap();
        let old_from = std::fs::read_to_string(&from).unwrap();
        let files = vec![
            RenameFile {
                file: a.clone(),
                rel: "a.php".into(),
                bom: false,
                text: old_a.clone(),
                new_text: "<?php new New();\n".into(),
                fingerprint: crate::edit::fingerprint(&a).unwrap(),
                edits: Vec::new(),
            },
            RenameFile {
                file: from.clone(),
                rel: "New.php".into(),
                bom: false,
                text: old_from.clone(),
                new_text: "<?php class New {}\n".into(),
                fingerprint: crate::edit::fingerprint(&from).unwrap(),
                edits: Vec::new(),
            },
        ];
        // What a rename did: both texts written, then the file renamed.
        for f in &files {
            let fingerprint = crate::edit::fingerprint(&f.file).unwrap();
            crate::edit::write_atomic(&f.file, f.bom, &f.new_text, &fingerprint).unwrap();
        }
        std::fs::rename(&from, &to).unwrap();
        assert!(to.exists() && !from.exists());
        let moved = FileMove {
            from: from.clone(),
            to: to.clone(),
            from_rel: "Old.php".into(),
            to_rel: "New.php".into(),
        };
        let (restored, failed) = undo_rename(&files, &[0, 1], Some(&moved));
        assert_eq!(restored, vec!["Old.php", "a.php"]);
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), old_a);
        assert!(from.exists() && !to.exists());
        assert_eq!(std::fs::read_to_string(&from).unwrap(), old_from);
        // The mode the file had is kept (a rename keeps it, and so does the way back).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&from).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        // A name that could not be put back (a folder stands there now): the file keeps its
        // new text under its new name, the answer says so, and the other file is put back.
        crate::edit::write_atomic(
            &from,
            false,
            &files[1].new_text,
            &crate::edit::fingerprint(&from).unwrap(),
        )
        .unwrap();
        std::fs::rename(&from, &to).unwrap();
        std::fs::create_dir_all(&from).unwrap();
        let (restored, failed) = undo_rename(&files, &[0, 1], Some(&moved));
        std::fs::remove_dir(&from).unwrap();
        assert_eq!(restored, vec!["a.php"]);
        assert_eq!(failed, vec!["Old.php (still at New.php)"]);
        assert_eq!(
            std::fs::read_to_string(&to).unwrap(),
            "<?php class New {}\n"
        );
    }

    #[test]
    fn restore_notes_name_what_is_back() {
        // Nothing to put back (the first write failed): no talk of a restore.
        assert_eq!(restore_note(&[], &[]), "");
        assert_eq!(
            restore_note(&["Old.php".into(), "a.php".into()], &[]),
            "; restored: Old.php, a.php"
        );
        assert_eq!(
            restore_note(&["a.php".into()], &["Old.php (still at New.php)".into()]),
            "; restored: a.php; could not restore: Old.php (still at New.php)"
        );
    }

    #[test]
    fn language_roots_and_scan() {
        let t = Temp::new();
        let inner = t.0.join("inner");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        let file = inner.join("src/a.go");
        std::fs::write(&file, "").unwrap();
        std::fs::write(inner.join("go.mod"), "").unwrap();
        assert_eq!(server_root(&file, &t.0, Lang::Go), (inner.clone(), false));
        std::fs::write(t.0.join("go.work"), "").unwrap();
        assert_eq!(server_root(&file, &t.0, Lang::Go), (t.0.clone(), false));
        for (language, marker) in [
            (Lang::TypeScript, "package.json"),
            (Lang::Python, "pyproject.toml"),
            (Lang::Php, "composer.json"),
            (Lang::Dart, "pubspec.yaml"),
        ] {
            std::fs::write(inner.join(marker), "").unwrap();
            std::fs::write(t.0.join(marker), "").unwrap();
            assert_eq!(server_root(&file, &t.0, language), (t.0.clone(), false));
        }
        std::fs::create_dir_all(t.0.join("node_modules")).unwrap();
        std::fs::write(t.0.join("node_modules/a.py"), "").unwrap();
        assert!(scan_sources(&t.0, Lang::Python).is_empty());
        assert_eq!(scan_sources(&t.0, Lang::Go), vec![file]);
        // Shell scripts have no project file: the walk ends at the git root, the project
        // root here, and nothing counts as missing.
        let script = t.0.join("scripts/a.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "").unwrap();
        assert_eq!(server_root(&script, &t.0, Lang::Bash), (t.0.clone(), false));
        assert_eq!(scan_sources(&t.0, Lang::Bash), vec![script]);
    }

    #[test]
    fn language_symbol_normalization() {
        let ts = parse(
            r#"[{"name":"z","range":{"start":{"line":4,"character":0}}},{"name":"a","range":{"start":{"line":1,"character":0}},"children":[{"name":"b","range":{"start":{"line":3}}},{"name":"a","range":{"start":{"line":2}}}]}]"#,
        );
        let ts = normalize_symbols(ts, Lang::TypeScript);
        assert_eq!(ts.as_array().unwrap()[0].str_at("name"), Some("a"));
        assert_eq!(
            ts.as_array().unwrap()[0]
                .get("children")
                .unwrap()
                .as_array()
                .unwrap()[0]
                .str_at("name"),
            Some("a")
        );
        let go = normalize_symbols(parse(r#"[{"name":"(*List[T]).Push","kind":6}]"#), Lang::Go);
        let mut found = Vec::new();
        for pattern in ["Push", "List/Push", "/List/Push"] {
            find_in_tree(
                go.as_array().unwrap(),
                &mut Vec::new(),
                pattern,
                false,
                None,
                &mut found,
                Lang::Go,
                "utf-16",
            );
        }
        assert_eq!(found.len(), 3);
        let py = normalize_symbols(
            parse(
                r#"[{"name":"f","kind":12,"children":[{"name":"x","kind":13},{"name":"inner","kind":12}]}]"#,
            ),
            Lang::Python,
        );
        assert_eq!(
            py.as_array().unwrap()[0]
                .get("children")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let dart = normalize_symbols(
            parse(
                r#"[{"name":"Greeting","kind":5,"children":[{"name":"Greeting","kind":9},{"name":"named","kind":9},{"name":"render","kind":6}]}]"#,
            ),
            Lang::Dart,
        );
        let names: Vec<_> = dart.as_array().unwrap()[0]
            .get("children")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.str_at("name"))
            .collect();
        assert_eq!(names, ["named", "render"]);
    }

    #[test]
    fn server_root_workspace_and_crate() {
        let t = Temp::new();
        let krate = t.0.join("crate");
        std::fs::create_dir_all(krate.join("src")).unwrap();
        let file = krate.join("src/lib.rs");
        std::fs::write(krate.join("Cargo.toml"), "[package]\nname = 'x'\n").unwrap();
        assert_eq!(server_root(&file, &t.0, Lang::Rust), (krate.clone(), false));
        std::fs::write(t.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(server_root(&file, &t.0, Lang::Rust), (t.0.clone(), false));
    }

    #[test]
    fn server_root_missing_and_git_file_boundary() {
        let t = Temp::new();
        let worktree = t.0.join("worktree");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        let file = worktree.join("src/lib.rs");
        assert_eq!(server_root(&file, &t.0, Lang::Rust), (t.0.clone(), true));
        std::fs::write(t.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(server_root(&file, &t.0, Lang::Rust), (worktree, true));
    }

    #[test]
    fn server_root_setup_and_requirements_do_not_bound_python() {
        let t = Temp::new();
        let tool = t.0.join("tools/audio");
        std::fs::create_dir_all(&tool).unwrap();
        std::fs::create_dir_all(t.0.join("tests")).unwrap();
        std::fs::create_dir(t.0.join(".git")).unwrap();
        std::fs::write(t.0.join("tests/test_audio.py"), "").unwrap();
        std::fs::write(tool.join("requirements.txt"), "").unwrap();
        std::fs::write(tool.join("setup.py"), "").unwrap();
        std::fs::write(tool.join("setup.cfg"), "").unwrap();
        let file = tool.join("convert.py");
        std::fs::write(&file, "").unwrap();
        // setup.py, setup.cfg and requirements.txt do not bound a project: the git root is
        // taken, not the tool folder, so the tests beside it are seen; the answer says the
        // repository has no project file.
        assert_eq!(server_root(&file, &t.0, Lang::Python), (t.0.clone(), true));
        std::fs::write(tool.join("pyproject.toml"), "").unwrap();
        assert_eq!(
            server_root(&file, &t.0, Lang::Python),
            (tool.clone(), false)
        );
        std::fs::write(t.0.join("pyrightconfig.json"), "").unwrap();
        // The outermost of the two wins.
        assert_eq!(server_root(&file, &t.0, Lang::Python), (t.0.clone(), false));
        std::fs::remove_file(tool.join("pyproject.toml")).unwrap();
        std::fs::remove_file(t.0.join("pyrightconfig.json")).unwrap();
        // Without a git root the project root is the stop.
        std::fs::remove_dir(t.0.join(".git")).unwrap();
        assert_eq!(server_root(&file, &t.0, Lang::Python), (t.0.clone(), true));
        // Above the session root nothing is looked at.
        assert_eq!(
            server_root(&file, &tool, Lang::Python),
            (tool.clone(), true)
        );
    }

    #[test]
    fn the_scan_says_what_it_did_not_search() {
        let t = Temp::new();
        for dir in [
            "internal/cache",
            "var",
            "node_modules/x",
            "env",
            "php/var",
            ".git",
        ] {
            std::fs::create_dir_all(t.0.join(dir)).unwrap();
            std::fs::write(t.0.join(dir).join("a.go"), "// oldName\n").unwrap();
        }
        std::fs::write(t.0.join("env/pyvenv.cfg"), "").unwrap();
        std::fs::write(t.0.join("php/composer.json"), "{}").unwrap();
        std::fs::write(t.0.join("latin.go"), b"// oldName \xe9\n").unwrap();
        std::fs::write(t.0.join("latin.png"), b"\xe9").unwrap();
        let scan = scan_names(&t.0, Lang::Go, "oldName", None, None);
        assert_eq!(
            scan.leftovers,
            [
                (relative(&t.0, &t.0.join("internal/cache/a.go")), 1),
                (relative(&t.0, &t.0.join("var/a.go")), 1)
            ]
        );
        assert_eq!(
            scan.unread,
            [
                "env/".to_owned(),
                "latin.go (not UTF-8, too large or not readable)".to_owned(),
                "node_modules/".to_owned(),
                format!("{}/", relative(&t.0, &t.0.join("php/var"))),
            ]
        );
        assert_eq!(scan_sources(&t.0, Lang::Go).len(), 3);
        assert_eq!(format_unread(&[]), None);
        let many: Vec<_> = (0..10).map(|n| n.to_string()).collect();
        assert_eq!(
            format_unread(&many).unwrap(),
            "not searched: 0 · 1 · 2 · 3 · 4 · 5 · 6 · 7 · and 2 more"
        );
    }

    #[test]
    fn a_long_line_is_shown_around_the_use() {
        assert_eq!(shortened("$a->old();", 4), "$a->old();");
        let line = format!("{}->old();{}", "é".repeat(5000), "x".repeat(5000));
        let shown = shortened(&line, 10_002);
        assert_eq!(shown.chars().count(), 202);
        assert!(shown.starts_with('…') && shown.ends_with('…') && shown.contains("->old()"));
        assert!(!shortened(&line, 0).starts_with('…'));
        assert!(!shortened(&line, line.len()).ends_with('…'));
    }

    #[test]
    fn components_are_searched_for_typescript_names() {
        let t = Temp::new();
        for file in ["a.ts", "b.vue", "c.svelte", "d.py"] {
            std::fs::write(t.0.join(file), "greet()\n").unwrap();
        }
        let files: Vec<String> = leftover_lines(&t.0, Lang::TypeScript, "greet")
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        assert_eq!(files, ["a.ts", "b.vue", "c.svelte"]);
    }

    #[test]
    fn server_root_python_projects_of_their_own() {
        let t = Temp::new();
        std::fs::create_dir(t.0.join(".git")).unwrap();
        let backend = t.0.join("backend");
        std::fs::create_dir_all(backend.join("src/acme")).unwrap();
        std::fs::create_dir_all(backend.join("tests")).unwrap();
        let root = |file: &str| server_root(&backend.join(file), &t.0, Lang::Python);
        assert_eq!(root("tests/test_core.py"), (t.0.clone(), true));
        for marker in ["requirements.txt", "setup.py"] {
            std::fs::write(backend.join(marker), "").unwrap();
            for file in ["src/acme/core.py", "tests/test_core.py"] {
                assert_eq!(root(file), (backend.clone(), false));
            }
            std::fs::remove_file(backend.join(marker)).unwrap();
        }
        std::fs::write(backend.join("requirements.txt"), "").unwrap();
        std::fs::remove_dir_all(backend.join("src")).unwrap();
        // An environment of its own.
        std::fs::create_dir(backend.join(".venv")).unwrap();
        assert_eq!(root("app.py"), (t.0.clone(), true));
        std::fs::write(backend.join(".venv/pyvenv.cfg"), "").unwrap();
        assert_eq!(root("app.py"), (backend.clone(), false));
        std::fs::write(t.0.join("pyproject.toml"), "").unwrap();
        assert_eq!(root("app.py"), (t.0.clone(), false));
    }

    /// Which folder is the root when a project file stands in more than one, or in one that
    /// may be a tool folder: how the code around it imports it says so.
    #[test]
    fn server_root_python_follows_the_imports() {
        let root = |files: &[(&str, &str)], file: &str| {
            let t = Temp::new();
            std::fs::create_dir(t.0.join(".git")).unwrap();
            for (path, text) in files {
                std::fs::create_dir_all(t.0.join(path).parent().unwrap()).unwrap();
                std::fs::write(t.0.join(path), text).unwrap();
            }
            let (root, _) = server_root(&t.0.join(file), &t.0, Lang::Python);
            root.strip_prefix(&t.0)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        let inner = [
            ("requirements.txt", ""),
            ("lib/pyproject.toml", ""),
            ("lib/core.py", ""),
        ];
        let with = |test: &'static str| {
            let mut files = inner.to_vec();
            files.push(("tests/test_core.py", test));
            root(&files, "lib/core.py")
        };
        for test in [
            "from lib.core import x\n",
            "import os, lib.core as c\n",
            "from lib import (  # all\n    other,\n    core,\n)\n",
            "from lib import \\\n    core\n",
        ] {
            assert_eq!(with(test), "", "{test}");
        }
        for test in [
            "from core import x\n",
            // Not there: an installed package of the same name.
            "from lib.other import x\n",
            "import lib\n",
            "from .lib.core import x\n",
            "from library.core import x\n",
            "# from lib.core import x\n",
        ] {
            assert_eq!(with(test), "lib", "{test}");
        }
        let nested = [
            ("setup.py", ""),
            ("lib/setup.py", ""),
            ("lib/src/core.py", ""),
            ("tests/test_core.py", "from lib.src.core import x\n"),
        ];
        assert_eq!(root(&nested, "lib/src/core.py"), "");
        // A package named as its folder.
        let named = [
            ("lib/setup.py", ""),
            ("lib/src/lib/core.py", ""),
            ("lib/tests/test_core.py", "from lib.core import x\n"),
        ];
        assert_eq!(root(&named, "lib/src/lib/core.py"), "lib");
        let tool = [
            ("tools/audio/requirements.txt", ""),
            ("tools/audio/src/core.py", ""),
            ("tests/test_core.py", "from tools.audio.src import core\n"),
        ];
        assert_eq!(root(&tool, "tools/audio/src/core.py"), "");
        assert_eq!(root(&tool[..2], "tools/audio/src/core.py"), "tools/audio");
    }

    #[test]
    fn edits_wait_only_for_edits_of_the_same_path() {
        let locks = WriteLocks::default();
        let soon = || Instant::now() + Duration::from_millis(50);
        let file = locks.acquire(Path::new("/p/a/one.rs"), soon()).unwrap();
        assert!(locks.acquire(Path::new("/p/a/two.rs"), soon()).is_ok());
        assert!(locks.acquire(Path::new("/p/b"), soon()).is_ok());
        for path in ["/p/a/one.rs", "/p/a", "/p"] {
            let error = locks.acquire(Path::new(path), soon()).err().unwrap();
            assert!(error.contains("nothing was changed; call again"), "{error}");
        }
        std::thread::scope(|s| {
            let project = s.spawn(|| {
                locks
                    .acquire(Path::new("/p"), Instant::now() + Duration::from_secs(10))
                    .is_ok()
            });
            std::thread::sleep(Duration::from_millis(20));
            drop(file);
            assert!(project.join().unwrap());
        });
        assert!(lock(&locks.queue).0.is_empty());
    }

    #[test]
    fn a_waiting_rename_goes_before_later_edits() {
        let locks = WriteLocks::default();
        let soon = || Instant::now() + Duration::from_millis(50);
        let first = locks.acquire(Path::new("/p/one.rs"), soon()).unwrap();
        std::thread::scope(|s| {
            let project = s.spawn(|| {
                locks
                    .acquire(Path::new("/p"), Instant::now() + Duration::from_secs(10))
                    .is_ok()
            });
            while lock(&locks.queue).0.len() < 2 {
                std::thread::sleep(Duration::from_millis(1));
            }
            // The file is free, but the rename came before.
            assert!(locks.acquire(Path::new("/p/two.rs"), soon()).is_err());
            assert!(locks.acquire(Path::new("/q/two.rs"), soon()).is_ok());
            drop(first);
            assert!(project.join().unwrap());
        });
        assert!(locks.acquire(Path::new("/p/two.rs"), soon()).is_ok());
        assert!(lock(&locks.queue).0.is_empty());
    }

    #[test]
    fn checked_path_inside_outside_and_directory() {
        let t = Temp::new();
        let root = t.0.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("inside.rs"), "").unwrap();
        let outside = t.0.join("outside.rs");
        std::fs::write(&outside, "").unwrap();
        assert_eq!(
            checked_path(&root, "inside.rs").unwrap(),
            canonical(&root.join("inside.rs")).unwrap()
        );
        for raw in ["../outside.rs", outside.to_str().unwrap(), "."] {
            assert!(
                checked_path(&root, raw)
                    .unwrap_err()
                    .contains("is outside the project root"),
                "{raw}"
            );
        }
    }

    /// Two Windows paths as text, in any of the forms Windows writes them: the comparison
    /// `contains` makes on Windows, which runs here on the text alone.
    #[test]
    fn windows_paths_below_a_root_as_text() {
        assert_eq!(windows_text(r"\\?\UNC\Server\Share\a"), r"\\Server\Share\a");
        assert_eq!(windows_text(r"\\?\D:\a"), r"D:\a");
        assert_eq!(windows_text(r"D:/a/"), r"D:\a\");
        assert_eq!(windows_text(r"\\?\unc\Server\Share\a"), r"\\Server\Share\a");
        assert_eq!(windows_text(r"D:\a\b"), r"D:\a\b");
        // Only what is absolute and resolved is compared at all.
        for path in [
            "",
            r"D:",
            r"D:a",
            r"a",
            r"\\server",
            r"\\.\D:\a",
            r"D:\a\.\b",
        ] {
            assert!(windows_parts(path).is_none(), "{path}");
        }
        assert_eq!(windows_parts(r"\\?\UNC\s\sh\A").unwrap(), [r"\\s\sh", "a"]);
        assert_eq!(windows_parts(r"D:\").unwrap(), ["d:"]);
        assert_eq!(windows_parts("/p/A").unwrap(), [r"\", "p", "a"]);
        assert_eq!(windows_parts(r"D:/A/B/").unwrap(), ["d:", "a", "b"]);
        check_windows_paths(windows_contains);
    }

    /// The same through `contains` itself, with the paths as `Path`s.
    #[cfg(windows)]
    #[test]
    fn windows_paths_below_a_root() {
        check_windows_paths(|root, file| contains(Path::new(root), Path::new(file)));
    }

    /// `contains` is right on these pairs, whatever it is given them as.
    fn check_windows_paths(contains: impl Fn(&str, &str) -> bool) {
        // A drive root in each form, and what lies below it; the root of the file itself.
        for (root, file) in [
            (r"\\?\D:\", r"D:\a\b\c.rs"),
            (r"D:\", r"\\?\D:\a\b\c.rs"),
            (r"\\?\D:\", r"\\?\D:\"),
            (r"D:\", r"d:/"),
            (r"D:\a\", r"\\?\D:\a"),
            (r"D:\a", r"\\?\D:\a\b\c.rs"),
            (r"d:\A", r"D:/a/b"),
            (r"\\?\D:\a\b", r"D:\a\b"),
            (r"\\?\D:\a\b\", r"d:/a/b/"),
            // A network share in each form is one component.
            (r"\\server\share", r"\\?\UNC\server\share\a\b.rs"),
            (r"\\?\UNC\server\share", r"\\SERVER\share\a"),
            (r"\\?\UNC\server\share\a", r"\\server\share\a"),
            (r"\\server\share\", r"\\?\UNC\server\share\a"),
            // Without a drive, both alike.
            ("/p", "/p/a/one.rs"),
            (r"\p\a", "/P/a"),
        ] {
            assert!(contains(root, file), "{root} ~ {file}");
        }
        // Not below: a name that begins with the root's last component, a file above the
        // root, another drive, another share, a share that begins like the root's, a
        // root-relative path and a relative one, a drive without its root, `..` in it.
        for (root, file) in [
            (r"D:\a", r"D:\ab"),
            (r"\\?\D:\a\b", r"D:\a"),
            (r"D:\a\b", r"D:\a\b\c\..\.."),
            (r"D:\", r"E:\"),
            (r"D:\", r"E:\a"),
            (r"\\?\D:\", r"E:\a"),
            (r"\\server\share", r"\\server\share2\a"),
            (r"\\server\share", r"\\server2\share\a"),
            (r"\\server\share", r"\\other\share\a"),
            (r"\\server\share", r"\server\share\a"),
            (r"\\?\UNC\server\share\a", r"\\?\UNC\server\share\b"),
            (r"D:\", r"\a"),
            (r"\", r"D:\a"),
            ("/p/a", "/p/ab"),
            (r"D:\", r"a\b"),
            (r"D:\a", r"D:b"),
            (r"D:", r"D:\a"),
            (r"D:\a\..\b", r"D:\a\..\b"),
            (r"", r"D:\a"),
            (r"\\.\D:\a", r"\\.\D:\a"),
        ] {
            assert!(!contains(root, file), "{root} ~ {file}");
        }
    }

    /// The same with the paths of this machine: the drive as the top of the file system,
    /// as `declared` reads below it, and a file of the repository.
    #[cfg(windows)]
    #[test]
    fn windows_drive_root_contains_the_project() {
        let dir = canonical(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        assert!(
            !dir.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            dir.display()
        );
        // What `canonicalize` answers, and what `declared` makes of either form: the top of
        // the file system, as `Path::ancestors` gives it, prefix taken off or kept.
        let raw = dir.canonicalize().unwrap();
        assert!(
            raw.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            raw.display()
        );
        for project in [dir.as_path(), raw.as_path()] {
            let top = project.ancestors().last().unwrap();
            assert!(contains(top, &dir), "{} ~ {}", top.display(), dir.display());
            assert!(contains(top, &project.join("src")), "{}", top.display());
            assert!(!contains(&project.join("src"), &dir), "{}", top.display());
            let text = project_text(top, &project.join("Cargo.toml")).unwrap();
            assert!(text.contains("[package]"), "{}", top.display());
        }
        let top = canonical(dir.ancestors().last().unwrap()).unwrap();
        assert!(
            contains(&top, &dir),
            "{} ~ {}",
            top.display(),
            dir.display()
        );
        assert!(contains(&dir, &dir));
        assert!(!contains(&dir, &top));
        // What `project_text` reads below the top of the file system, and what it refuses
        // below a folder of the repository.
        let file = dir.join("Cargo.toml");
        let text = project_text(&top, &file).unwrap();
        assert!(text.contains("[package]"), "{text}");
        let src = dir.join("src");
        let why = project_text(&src, &file).unwrap_err();
        assert!(why.contains("outside the project root"), "{why}");
        assert!(project_text(&src, &src.join("main.rs")).is_ok());
    }

    #[test]
    fn seen_set_refuses_records_replacement_and_clears() {
        let path = Path::new("src/a.rs");
        let mut seen = SeenSet::default();
        let old = "fn a() {}";
        let err = require_seen(&mut seen, path, "a", "a.rs", 1, 1, old).unwrap_err();
        assert_eq!(
            err,
            "not replaced: this session has not read a as it is now. Its current text, a.rs 1-1:\n<<<\nfn a() {}\n>>>\nCall replace_symbol again to replace it."
        );
        assert!(seen.contains_symbol(path, old));
        assert!(require_seen(&mut seen, path, "a", "a.rs", 1, 1, old).is_ok());
        let new_text = "fn a() { 1 }";
        seen.note(path, new_text);
        assert!(seen.contains_symbol(path, new_text));
        assert!(require_seen(&mut seen, path, "a", "a.rs", 1, 1, new_text).is_ok());

        let mut full = SeenSet::default();
        for hash in 0..SEEN_LIMIT as u64 {
            full.add(hash);
        }
        assert_eq!(full.hashes.len(), SEEN_LIMIT);
        full.add(0);
        assert_eq!(full.hashes.len(), SEEN_LIMIT);
        full.add(SEEN_LIMIT as u64);
        assert_eq!(full.hashes.len(), 1);
        assert!(full.hashes.contains(&(SEEN_LIMIT as u64)));
        assert!(!full.hashes.contains(&0));
    }

    #[test]
    fn printed_body_is_remembered_only_when_whole() {
        let text = "/// doc\nfn foo() {}\n";
        let tree = parse(
            r#"[{"name":"foo","kind":12,"range":{"start":{"line":1,"character":0},"end":{"line":1,"character":11}},"selectionRange":{"start":{"line":1,"character":3},"end":{"line":1,"character":6}}}]"#,
        );
        let mut found = Vec::new();
        find_in_tree(
            tree.as_array().unwrap(),
            &mut Vec::new(),
            "foo",
            false,
            None,
            &mut found,
            Lang::Rust,
            "utf-8",
        );
        let (_, bodies) = render_found("a.rs", text, &found, 20, true);
        assert_eq!(bodies, vec!["/// doc\nfn foo() {}".to_string()]);
        let path = Path::new("a.rs");
        let mut seen = SeenSet::default();
        seen.note(path, &bodies[0]);
        assert!(require_seen(&mut seen, path, "foo", "a.rs", 1, 2, &bodies[0]).is_ok());

        let flat = parse(
            r#"[{"name":"foo","kind":12,"range":{"start":{"line":0},"end":{"line":0}},"selectionRange":{"start":{"line":0}}}]"#,
        );
        found.clear();
        find_in_tree(
            flat.as_array().unwrap(),
            &mut Vec::new(),
            "foo",
            false,
            None,
            &mut found,
            Lang::Rust,
            "utf-16",
        );
        let (_, bodies) = render_found("a.rs", &"x".repeat(20_001), &found, 20, true);
        assert!(bodies.is_empty());
        let (_, bodies) = render_found("a.rs", &"y".repeat(19_920), &found, 20, true);
        assert!(bodies.is_empty());
    }

    #[test]
    fn write_arguments() {
        let empty = parse(r#"{"name":"a","path":"a.rs","text":" \n\t"}"#);
        assert_eq!(
            parse_write(Some(&empty), false).unwrap_err(),
            "text must not be empty"
        );
        let missing = parse(r#"{"name":"a","path":"a.rs","text":"fn a() {}"}"#);
        assert_eq!(
            parse_write(Some(&missing), true).unwrap_err(),
            "where must be \"before\" or \"after\""
        );
        let ok = parse(r#"{"name":"a","path":"a.rs","text":"fn a() {}","where":"after","line":2}"#);
        let input = parse_write(Some(&ok), true).unwrap();
        assert_eq!(input.line, Some(2));
        assert_eq!(input.place, Some(crate::edit::Place::After));
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;
    #[test]
    fn recovery_decisions() {
        let now = Instant::now();
        assert_eq!(recovery(&[], now), Recovery::Start);
        assert_eq!(recovery(&[now], now), Recovery::Wait(1));
        assert_eq!(recovery(&[now, now], now), Recovery::Wait(5));
        assert_eq!(recovery(&[now, now, now], now), Recovery::Broken);
        assert_eq!(
            recovery(&[now, now, now], now + Duration::from_secs(600)),
            Recovery::Start
        );
        let later = now + Duration::from_secs(600);
        assert_eq!(recovery(&[now, now, now, later], later), Recovery::Broken);
        assert_eq!(
            recovery(
                &[
                    now,
                    now + Duration::from_secs(301),
                    now + Duration::from_secs(602)
                ],
                now + Duration::from_secs(602)
            ),
            Recovery::Wait(25)
        );
    }
}

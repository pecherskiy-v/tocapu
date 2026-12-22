//! Swift without Package.swift (an Xcode or XcodeGen project, or loose files) gives
//! sourcekit-lsp nothing to work from: it compiles each file alone and answers "0
//! references". tocapu writes a compilation database for the whole tree, indexes it with
//! swiftc into a folder under its home, and starts sourcekit-lsp there (measured: an
//! absolute `compilationDatabase.searchPaths` into the project did not work; opening the
//! folder with the database did). The project itself is not written to.
//!
//! Every target's files go into one module, named after the app target, so a shared
//! source has one USR and `import AppModule` in a test is harmless. Errors in the sources
//! (a missing third-party module) do not stop the indexing; a toolchain that produces no
//! index at all does, and then `references` and `rename` are refused with the reason.

use crate::json::{self, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// Folders whose Swift is output or someone else's: none of it belongs to the tree. Hidden
/// folders (`.build`, `.swiftpm`, `.git`) and `*.xcodeproj` / `*.xcworkspace` bundles are
/// skipped as well.
const SKIP: [&str; 12] = [
    "node_modules",
    "target",
    "vendor",
    "venv",
    "__pycache__",
    "dist",
    "build",
    "Pods",
    "Carthage",
    "DerivedData",
    "SourcePackages",
    "checkouts",
];
/// Project files sourcekit-lsp reads itself: with one of them tocapu makes no index.
const READ_BY_SERVER: [&str; 3] = ["Package.swift", "buildServer.json", "compile_commands.json"];
const STOPPED: &str = "the daemon is stopping";
const NO_DEADLINE: Duration = Duration::from_secs(600);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn obj(items: Vec<(&str, Value)>) -> Value {
    Value::Obj(items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}
fn s(text: &str) -> Value {
    Value::Str(text.to_owned())
}
fn array(items: Vec<Value>) -> Value {
    Value::Arr(items)
}

/// The folder tocapu takes as the Swift project of `file` (macOS): the nearest folder, up
/// to the git root, that sourcekit-lsp reads by itself, else the nearest Xcode or XcodeGen
/// project, else the file's own folder. Loose files are a project too: tocapu indexes them.
pub fn root(file: &Path, session: &Path) -> PathBuf {
    let start = if file.is_dir() {
        file.to_path_buf()
    } else {
        file.parent().unwrap_or(session).to_path_buf()
    };
    let stop = start
        .ancestors()
        .take_while(|p| p.starts_with(session))
        .find(|p| p.join(".git").exists())
        .map_or_else(|| session.to_path_buf(), Path::to_path_buf);
    let mut dir = start.clone();
    loop {
        if READ_BY_SERVER.iter().any(|m| dir.join(m).is_file()) || xcode_project(&dir) {
            return dir;
        }
        if dir == stop {
            return start;
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => return start,
        }
    }
}

fn xcode_project(dir: &Path) -> bool {
    dir.join("project.yml").is_file()
        || std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".xcodeproj") || name.ends_with(".xcworkspace")
            })
        })
}

/// Every `.swift` file under `dir`, in a stable order.
pub fn scan(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                if path.extension().is_some_and(|e| e == "swift") {
                    out.push(path);
                }
            } else if kind.is_dir() && !skipped(&path, entry.file_name().to_string_lossy().as_ref())
            {
                walk(&path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

fn skipped(path: &Path, name: &str) -> bool {
    name.starts_with('.')
        || SKIP.contains(&name)
        || path
            .extension()
            .is_some_and(|e| e == "xcodeproj" || e == "xcworkspace")
        || path.join("Package.swift").is_file()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sdk {
    /// An app: the simulator SDK has UIKit and the testing libraries.
    Simulator,
    Macosx,
}
impl Sdk {
    fn name(self) -> &'static str {
        match self {
            Self::Simulator => "iphonesimulator",
            Self::Macosx => "macosx",
        }
    }
    fn platform(self) -> &'static str {
        match self {
            Self::Simulator => "iOS",
            Self::Macosx => "macOS",
        }
    }
    fn environment(self) -> &'static str {
        match self {
            Self::Simulator => "ios",
            Self::Macosx => "macosx",
        }
    }
}

/// `import UIKit` anywhere in the sources makes it an iOS app.
pub fn imports_uikit(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line == "import UIKit" || line.starts_with("import UIKit.")
    })
}

/// What a project.yml (XcodeGen) or a project.pbxproj says, read by lines: no YAML or
/// plist grammar, only what tocapu can use.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Project {
    pub name: Option<String>,
    /// The deployment targets named, `("iOS", "18.0")`, in the order the file has them.
    pub deployments: Vec<(&'static str, String)>,
    pub swift_version: Option<String>,
    /// The `application` target, whose name becomes the module name.
    pub app_target: Option<String>,
}

fn scalar(text: &str) -> Option<&str> {
    let text = text.split('#').next()?.trim();
    let quoted = |quote: char| {
        text.strip_prefix(quote)
            .and_then(|rest| rest.split(quote).next())
    };
    let text = quoted('"')
        .or_else(|| quoted('\''))
        .unwrap_or_else(|| text.split_whitespace().next().unwrap_or(text));
    (!text.is_empty()).then_some(text)
}

/// The lines under `key:` at any indent, up to the next line at the key's indent or less.
fn block<'a>(lines: &'a [(usize, &'a str)], key: &str) -> Option<&'a [(usize, &'a str)]> {
    let prefix = format!("{key}:");
    let start = lines.iter().position(|(_, text)| {
        text.strip_prefix(&prefix)
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
    })?;
    let indent = lines[start].0;
    let end = lines[start + 1..]
        .iter()
        .position(|(i, _)| *i <= indent)
        .map_or(lines.len(), |n| start + 1 + n);
    Some(&lines[start + 1..end])
}

fn value<'a>(lines: &[(usize, &'a str)], key: &str) -> Option<&'a str> {
    let prefix = format!("{key}:");
    lines
        .iter()
        .find_map(|(_, text)| text.strip_prefix(&prefix).and_then(scalar))
}

fn deployment(version: &str, platform: &'static str) -> Option<(&'static str, String)> {
    let version = version.trim();
    (!version.is_empty()).then(|| (platform, version.to_owned()))
}
/// Sets the target of a platform, in place when the file names it again.
fn set_deployment(project: &mut Project, target: (&'static str, String)) {
    match project.deployments.iter_mut().find(|(p, _)| *p == target.0) {
        Some(slot) => *slot = target,
        None => project.deployments.push(target),
    }
}

pub fn project_yml(text: &str) -> Project {
    let lines: Vec<(usize, &str)> = text
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            (!trimmed.is_empty() && !trimmed.starts_with('#'))
                .then(|| (line.len() - trimmed.len(), trimmed))
        })
        .collect();
    let mut project = Project {
        name: lines
            .iter()
            .find(|(indent, text)| *indent == 0 && text.starts_with("name:"))
            .and_then(|(_, text)| scalar(&text["name:".len()..]))
            .map(str::to_owned),
        ..Project::default()
    };
    for (key, platform) in [
        ("IPHONEOS_DEPLOYMENT_TARGET", "iOS"),
        ("MACOSX_DEPLOYMENT_TARGET", "macOS"),
    ] {
        if let Some(target) = value(&lines, key).and_then(|v| deployment(v, platform)) {
            set_deployment(&mut project, target);
        }
    }
    if project.deployments.is_empty()
        && let Some(options) = block(&lines, "options")
        && let Some(targets) = block(options, "deploymentTarget")
    {
        for (platform, key) in [("iOS", "iOS"), ("macOS", "macOS")] {
            if let Some(target) = value(targets, key).and_then(|v| deployment(v, platform)) {
                project.deployments.push(target);
            }
        }
    }
    project.swift_version = value(&lines, "SWIFT_VERSION").map(str::to_owned);
    if let Some(targets) = block(&lines, "targets")
        && let Some(&(indent, _)) = targets.first()
    {
        let mut target = None;
        for (i, text) in targets {
            if *i == indent {
                target = text.strip_suffix(':').map(str::to_owned);
            } else if let (Some(name), Some("application")) =
                (&target, value(&[(*i, *text)], "type"))
            {
                project.app_target = Some(name.clone());
            }
        }
    }
    project
}

pub fn pbxproj(text: &str) -> Project {
    let mut project = Project::default();
    for line in text.lines() {
        if let Some((key, val)) = line.trim().split_once(" = ") {
            let val = val.trim_end_matches(';').trim_matches('"');
            match key.trim() {
                "IPHONEOS_DEPLOYMENT_TARGET" => {
                    if let Some(target) = deployment(val, "iOS") {
                        set_deployment(&mut project, target);
                    }
                }
                "MACOSX_DEPLOYMENT_TARGET" => {
                    if let Some(target) = deployment(val, "macOS") {
                        set_deployment(&mut project, target);
                    }
                }
                "SWIFT_VERSION" => project.swift_version = Some(val.to_owned()),
                _ => {}
            }
        }
    }
    let section = text
        .split("/* Begin PBXNativeTarget section */")
        .nth(1)
        .and_then(|rest| rest.split("/* End PBXNativeTarget section */").next());
    if let Some(section) = section {
        let mut object: Option<String> = None;
        for line in section.lines() {
            match &mut object {
                Some(body) => {
                    if line.trim() == "};" {
                        if body.contains("productType = \"com.apple.product-type.application\";") {
                            project.app_target = ["name", "productName"].iter().find_map(|key| {
                                body.lines().find_map(|l| {
                                    l.trim().strip_prefix(key)?.strip_prefix(" = ").map(|v| {
                                        v.trim_end_matches(';').trim_matches('"').to_owned()
                                    })
                                })
                            });
                        }
                        object = None;
                    } else {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
                None => {
                    if line.trim_end().ends_with("= {") {
                        object = Some(String::new());
                    }
                }
            }
        }
    }
    project
}

/// The module name: the target's, else the folder's, made an identifier.
pub fn module_name(name: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in name.trim().chars() {
        if c.is_alphanumeric() || c == '_' {
            if gap && !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            gap = false;
            if out.is_empty() && c.is_ascii_digit() {
                out.push('_');
            }
            out.push(c);
        } else {
            gap = true;
        }
    }
    if out.is_empty() {
        return "Main".to_owned();
    }
    if KEYWORDS.contains(&out.as_str()) {
        out.push('_');
    }
    out
}
const KEYWORDS: &[&str] = &[
    "as",
    "break",
    "case",
    "catch",
    "class",
    "continue",
    "default",
    "defer",
    "do",
    "else",
    "enum",
    "extension",
    "fallthrough",
    "false",
    "fileprivate",
    "for",
    "func",
    "guard",
    "if",
    "import",
    "in",
    "init",
    "inout",
    "internal",
    "is",
    "let",
    "nil",
    "open",
    "operator",
    "private",
    "protocol",
    "public",
    "repeat",
    "rethrows",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "switch",
    "throw",
];

/// The machine's architecture as a target triple names it.
pub fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    }
}

/// `arm64-apple-ios18.0-simulator`: an SDK version with three parts is cut to two.
pub fn triple(arch: &str, sdk: Sdk, version: &str) -> String {
    let version = version.split('.').take(2).collect::<Vec<_>>().join(".");
    let simulator = if sdk == Sdk::Simulator {
        "-simulator"
    } else {
        ""
    };
    format!("{arch}-apple-{}{version}{simulator}", sdk.environment())
}

/// `-swift-version` takes `6`, not the `6.0` a project file names.
pub fn swift_version(version: &str) -> Option<String> {
    let version = version.trim();
    let mut parts = version.split('.');
    if version.is_empty() {
        return None;
    }
    match (parts.next(), parts.next(), parts.next()) {
        (Some(major), Some("0"), None) => Some(major.to_owned()),
        (Some(_), Some(_), None) | (Some(_), None, None) => Some(version.to_owned()),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub sdk: Sdk,
    pub deployment: String,
    pub swift_version: Option<String>,
    pub module: String,
}

/// The compiler arguments of the module, without the input file; `swiftc` goes first.
pub fn arguments(settings: &Settings, sdk_path: &str, platform: &str, store: &Path) -> Vec<String> {
    let mut args = vec![
        "swiftc".to_owned(),
        "-module-name".to_owned(),
        settings.module.clone(),
        "-sdk".to_owned(),
        sdk_path.to_owned(),
        "-target".to_owned(),
        triple(arch(), settings.sdk, &settings.deployment),
    ];
    if let Some(version) = &settings.swift_version {
        args.extend(["-swift-version".to_owned(), version.clone()]);
    }
    args.extend([
        "-enable-testing".to_owned(),
        "-F".to_owned(),
        format!("{platform}/Developer/Library/Frameworks"),
        "-I".to_owned(),
        format!("{platform}/Developer/usr/lib"),
        "-index-store-path".to_owned(),
        store.to_string_lossy().into_owned(),
    ]);
    args
}

/// compile_commands.json: one entry per file, each naming the whole module, so that the
/// server type-checks an open file against the others (with the file alone, every
/// sibling type is "not found").
pub fn database(dir: &Path, files: &[PathBuf], args: &[String]) -> String {
    let all: Vec<String> = files
        .iter()
        .map(|file| file.to_string_lossy().into_owned())
        .collect();
    let entries: Vec<Value> = files
        .iter()
        .map(|file| {
            let mut arguments = args.to_vec();
            arguments.extend(all.iter().cloned());
            obj(vec![
                ("directory", s(&dir.to_string_lossy())),
                ("file", s(&file.to_string_lossy())),
                (
                    "arguments",
                    array(arguments.into_iter().map(Value::Str).collect()),
                ),
            ])
        })
        .collect();
    json::to_string(&Value::Arr(entries))
}

fn xcrun(sdk: Sdk, flag: &str) -> Result<String, String> {
    let out = Command::new("xcrun")
        .args(["--sdk", sdk.name(), flag])
        .output()
        .map_err(|e| format!("xcrun: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || text.is_empty() {
        return Err(format!(
            "xcrun --sdk {} {flag} failed: {}",
            sdk.name(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(text)
}

fn settings(root: &Path, files: &[PathBuf]) -> Result<Settings, String> {
    let project = match std::fs::read_to_string(root.join("project.yml")) {
        Ok(text) => project_yml(&text),
        Err(_) => std::fs::read_dir(root)
            .map(|entries| {
                let mut projects: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "xcodeproj"))
                    .collect();
                projects.sort();
                projects
                    .iter()
                    .find_map(|p| std::fs::read_to_string(p.join("project.pbxproj")).ok())
                    .map_or_else(Project::default, |text| pbxproj(&text))
            })
            .unwrap_or_default(),
    };
    let sdk = if files
        .iter()
        .any(|f| std::fs::read_to_string(f).is_ok_and(|t| imports_uikit(&t)))
    {
        Sdk::Simulator
    } else {
        Sdk::Macosx
    };
    let version = xcrun(sdk, "--show-sdk-version")?;
    // The target of the platform the sources need, else the first one named.
    let deployment = project
        .deployments
        .iter()
        .find(|(platform, _)| *platform == sdk.platform())
        .or(project.deployments.first())
        .map_or(version.clone(), |(_, version)| version.clone());
    let module = project.app_target.or(project.name).unwrap_or_else(|| {
        root.file_name()
            .map_or("Main".to_owned(), |n| n.to_string_lossy().into_owned())
    });
    Ok(Settings {
        sdk,
        deployment,
        swift_version: project.swift_version.and_then(|v| swift_version(&v)),
        module: module_name(&module),
    })
}

/// Modification time and length of each indexed file, as the index last saw them.
type Stamps = HashMap<PathBuf, (SystemTime, u64)>;

fn stamps(files: &[PathBuf]) -> Stamps {
    files
        .iter()
        .filter_map(|file| {
            let meta = std::fs::metadata(file).ok()?;
            Some((file.clone(), (meta.modified().ok()?, meta.len())))
        })
        .collect()
}

fn stamps_text(stamps: &Stamps) -> String {
    let entries: Vec<(String, Value)> = stamps
        .iter()
        .map(|(file, (time, len))| {
            let since = time
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default();
            (
                file.to_string_lossy().into_owned(),
                Value::Arr(vec![
                    Value::Num(since.as_secs() as f64),
                    Value::Num(f64::from(since.subsec_nanos())),
                    Value::Num(*len as f64),
                ]),
            )
        })
        .collect();
    json::to_string(&Value::Obj(entries))
}

fn parse_stamps(text: &str) -> Stamps {
    let Ok(Value::Obj(entries)) = json::parse(text) else {
        return HashMap::new();
    };
    entries
        .into_iter()
        .filter_map(|(file, stamp)| {
            let parts = stamp.as_array()?;
            let (Value::Num(secs), Value::Num(nanos), Value::Num(len)) =
                (parts.first()?, parts.get(1)?, parts.get(2)?)
            else {
                return None;
            };
            let time = SystemTime::UNIX_EPOCH + Duration::new(*secs as u64, *nanos as u32);
            Some((PathBuf::from(file), (time, *len as u64)))
        })
        .collect()
}

fn hash(path: &Path) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for b in path.to_string_lossy().bytes() {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
    }
    hash
}

/// The first error lines of swiftc's output, for the reason of a failure.
fn first_errors(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains(" error: "))
        .take(2)
        .map(|l| l.trim())
        .collect();
    if lines.is_empty() {
        stderr
            .lines()
            .last()
            .unwrap_or("no output")
            .trim()
            .to_owned()
    } else {
        lines.join(" | ")
    }
    .chars()
    .take(300)
    .collect()
}

/// An error that is not about the sources (`file:3:8: error:`): the toolchain itself failed.
fn toolchain_error(stderr: &str) -> Option<String> {
    stderr.lines().find_map(|line| {
        let before = line
            .strip_prefix("error: ")
            .map(|_| "")
            .or_else(|| line.split_once(": error: ").map(|(before, _)| before))?;
        let is_source = before.rsplit_once(':').is_some_and(|(rest, col)| {
            col.parse::<u32>().is_ok()
                && rest
                    .rsplit_once(':')
                    .is_some_and(|(_, n)| n.parse::<u32>().is_ok())
        });
        (!is_source).then(|| line.trim().chars().take(200).collect())
    })
}

fn killed(status: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

struct Running {
    file: PathBuf,
    object: PathBuf,
    child: Child,
    stderr: Option<JoinHandle<Vec<u8>>>,
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        kill(-(child.id() as i32), 9);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn prepare(mut cmd: Command) -> Result<(Child, JoinHandle<Vec<u8>>), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.read_to_end(&mut buffer);
        buffer
    });
    Ok((child, reader))
}

impl Running {
    fn spawn(cmd: Command, file: PathBuf, object: PathBuf) -> Result<Self, String> {
        let (child, stderr) = prepare(cmd)?;
        Ok(Self {
            file,
            object,
            child,
            stderr: Some(stderr),
        })
    }
    /// `None` while it runs. A cancelled job is killed and says so.
    fn poll(&mut self, cancel: &AtomicBool) -> Option<Result<(ExitStatus, String), String>> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                let text = self
                    .stderr
                    .take()
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                Some(Ok((status, String::from_utf8_lossy(&text).into_owned())))
            }
            Ok(None) => {
                if cancel.load(AtomicOrdering::SeqCst) {
                    kill_tree(&mut self.child);
                    let _ = self.stderr.take().map(JoinHandle::join);
                    Some(Err(STOPPED.to_owned()))
                } else {
                    None
                }
            }
            Err(e) => {
                kill_tree(&mut self.child);
                let _ = self.stderr.take().map(JoinHandle::join);
                Some(Err(e.to_string()))
            }
        }
    }
}

/// Runs one swiftc to the end (killed when `cancel` is set, or at `deadline`).
fn run(
    cmd: Command,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<(ExitStatus, String), String> {
    let mut job = Running::spawn(cmd, PathBuf::new(), PathBuf::new())?;
    loop {
        if let Some(result) = job.poll(cancel) {
            return result;
        }
        if Instant::now() >= deadline {
            kill_tree(&mut job.child);
            let _ = job.stderr.take().map(JoinHandle::join);
            return Err("swiftc ran past the deadline; call again".to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The index of one Swift project: its folder under the home, the files it covers, and
/// what the last build did.
pub struct Index {
    root: PathBuf,
    dir: PathBuf,
    swiftc: Mutex<PathBuf>,
    /// The compiler arguments every file shares (`swiftc` included, as the database names them).
    args: Mutex<Vec<String>>,
    jobs: usize,
    stamps: Mutex<Stamps>,
    /// Why the index could not be built; `None` when it exists.
    outcome: Mutex<Option<String>>,
    retry_at: Mutex<Instant>,
    building: Mutex<()>,
    /// Units were written since the server last read them; it imports them in the
    /// background, so answers right after that are partial until it is done.
    fresh: AtomicBool,
    /// Shared with the start that began this index, so that one signal ends both.
    cancel: Arc<AtomicBool>,
}

impl Index {
    /// `None` when sourcekit-lsp reads the project itself or this is not macOS. A project
    /// whose index cannot be built still gets one, with the reason, so that edits work and
    /// `references` can refuse with it.
    pub fn start(root: &Path, home: &Path, cancel: Arc<AtomicBool>) -> Option<Arc<Self>> {
        if !cfg!(target_os = "macos") || READ_BY_SERVER.iter().any(|m| root.join(m).is_file()) {
            return None;
        }
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let dir = home.join("swift").join(format!("{:016x}", hash(root)));
        // What an earlier run indexed, so that only what changed since is indexed again.
        let stamps = std::fs::read_to_string(dir.join("stamps.json"))
            .map(|text| parse_stamps(&text))
            .unwrap_or_default();
        let index = Arc::new(Self {
            root: root.to_path_buf(),
            dir,
            swiftc: Mutex::new(PathBuf::new()),
            args: Mutex::new(Vec::new()),
            jobs: (cores / 2).max(1),
            stamps: Mutex::new(stamps),
            outcome: Mutex::new(None),
            retry_at: Mutex::new(Instant::now()),
            building: Mutex::new(()),
            fresh: AtomicBool::new(false),
            cancel,
        });
        let _ = index.update(Instant::now() + NO_DEADLINE);
        Some(index)
    }
    /// The folder sourcekit-lsp is started in: the one with the database, when tocapu
    /// could make it; else the project, as before.
    pub fn workspace(&self) -> PathBuf {
        if self.database().is_file() {
            self.dir.clone()
        } else {
            self.root.clone()
        }
    }
    pub fn database(&self) -> PathBuf {
        self.dir.join("compile_commands.json")
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// Why there is no index to answer from.
    pub fn problem(&self) -> Option<String> {
        lock(&self.outcome).clone()
    }
    /// Whether units were written since the server's last import; says so once.
    pub fn settle_needed(&self) -> bool {
        self.fresh.swap(false, AtomicOrdering::SeqCst)
    }
    /// Ends the swiftc that may be running; the index is not used after this.
    pub fn stop(&self) {
        self.cancel.store(true, AtomicOrdering::SeqCst);
    }

    /// Brings the index in line with the folder; says whether the database changed. One
    /// builder at a time: a second call waits for the first, up to its deadline.
    pub fn refresh(&self, deadline: Instant) -> Result<bool, String> {
        let _guard = loop {
            match self.building.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(
                            "the Swift index is being updated by another call; call again"
                                .to_owned(),
                        );
                    }
                    std::thread::sleep(
                        Duration::from_millis(20)
                            .min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
            }
        };
        let result = self.update(deadline);
        if let Err(why) = &result
            && why != STOPPED
            && !self.has_units()
        {
            // Nothing to answer from: the refusal stands, and a new build is tried in a minute.
            self.failed(why.clone());
        }
        result
    }

    fn failed(&self, why: String) -> String {
        *lock(&self.outcome) = Some(why.clone());
        *lock(&self.retry_at) = Instant::now() + Duration::from_secs(60);
        why
    }

    fn update(&self, deadline: Instant) -> Result<bool, String> {
        if self.cancel.load(AtomicOrdering::SeqCst) {
            return Err(STOPPED.to_owned());
        }
        self.resolve().map_err(|why| self.failed(why))?;
        if self.problem().is_some() {
            // A failed build is tried again a minute later; until then the refusal stands.
            if Instant::now() >= *lock(&self.retry_at) {
                self.full(deadline)?;
            } else {
                return Ok(false);
            }
        }
        let files = scan(&self.root);
        let now = stamps(&files);
        let database_changed = self.write_database(&files)?;
        if !self.indexed() {
            self.full(deadline)?;
            return Ok(database_changed);
        }
        let work: Vec<PathBuf> = {
            let previous = lock(&self.stamps);
            now.iter()
                .filter(|(path, stamp)| previous.get(*path) != Some(*stamp))
                .map(|(path, _)| path.clone())
                .collect()
        };
        let removed = lock(&self.stamps).keys().any(|p| !now.contains_key(p));
        if !work.is_empty() || removed {
            let (done, problem) = self.reindex(&work, &files, deadline);
            if !done.is_empty() {
                self.fresh.store(true, AtomicOrdering::SeqCst);
            }
            let mut stamps = lock(&self.stamps);
            stamps.retain(|path, _| now.contains_key(path));
            for path in done {
                if let Some(stamp) = now.get(&path) {
                    stamps.insert(path, *stamp);
                }
            }
            drop(stamps);
            std::fs::write(
                self.dir.join("stamps.json"),
                stamps_text(&lock(&self.stamps)),
            )
            .map_err(|e| format!("{}: {e}", self.dir.display()))?;
            if let Some(problem) = problem {
                return Err(problem);
            }
        }
        Ok(database_changed)
    }

    fn resolve(&self) -> Result<(), String> {
        if !lock(&self.args).is_empty() {
            return Ok(());
        }
        let swiftc = Command::new("xcrun")
            .args(["--find", "swiftc"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .filter(|path| !path.is_empty())
            .ok_or("xcrun --find swiftc found no Swift compiler in the active toolchain (xcode-select -p)")?;
        let files = scan(&self.root);
        let settings = settings(&self.root, &files)?;
        let sdk_path = xcrun(settings.sdk, "--show-sdk-path")?;
        let platform = xcrun(settings.sdk, "--show-sdk-platform-path")?;
        *lock(&self.swiftc) = PathBuf::from(swiftc);
        *lock(&self.args) = arguments(&settings, &sdk_path, &platform, &self.dir.join("store"));
        Ok(())
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(lock(&self.swiftc).clone());
        cmd.args(lock(&self.args).iter().skip(1).cloned().collect::<Vec<_>>());
        cmd
    }

    fn settings_text(&self) -> String {
        json::to_string(&Value::Arr(
            lock(&self.args).iter().cloned().map(Value::Str).collect(),
        ))
    }

    /// True when the store has units from an earlier run with these settings, and tocapu
    /// knows which files they describe.
    fn indexed(&self) -> bool {
        self.has_units()
            && self.dir.join("stamps.json").is_file()
            && std::fs::read_to_string(self.dir.join("settings.json"))
                .is_ok_and(|text| text == self.settings_text())
    }

    fn has_units(&self) -> bool {
        std::fs::read_dir(self.dir.join("store")).is_ok_and(|levels| {
            levels.flatten().any(|level| {
                std::fs::read_dir(level.path().join("units")).is_ok_and(|units| {
                    units
                        .flatten()
                        .any(|u| u.file_type().is_ok_and(|t| t.is_file()))
                })
            })
        })
    }

    fn write_database(&self, files: &[PathBuf]) -> Result<bool, String> {
        let text = database(&self.dir, files, &lock(&self.args));
        let path = self.database();
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(false);
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let tmp = self.dir.join("compile_commands.json.tmp");
        std::fs::write(&tmp, &text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(true)
    }

    /// Indexes every file with one swiftc (`-c`, `-j` half the cores); the units land in
    /// the store, the objects are thrown away.
    fn full(&self, deadline: Instant) -> Result<(), String> {
        match self.build_all(deadline) {
            Ok(()) => {
                *lock(&self.outcome) = None;
                self.fresh.store(true, AtomicOrdering::SeqCst);
                Ok(())
            }
            Err(why) => Err(if why == STOPPED {
                why
            } else {
                self.failed(why)
            }),
        }
    }

    fn build_all(&self, deadline: Instant) -> Result<(), String> {
        let o = self.dir.join("o");
        std::fs::create_dir_all(&o).map_err(|e| format!("{}: {e}", o.display()))?;
        std::fs::create_dir_all(self.dir.join("store"))
            .map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let files = scan(&self.root);
        let mut cmd = self.command();
        cmd.current_dir(&o)
            .arg("-c")
            .arg(format!("-j{}", self.jobs))
            .args(["-Onone", "-continue-building-after-errors"])
            .args(self.inputs(&o, &files)?);
        let (status, stderr) = run(cmd, &self.cancel, deadline)?;
        if let Some(signal) = killed(&status) {
            return Err(format!(
                "swiftc was killed by signal {signal}: {}",
                first_errors(&stderr)
            ));
        }
        if let Some(error) = toolchain_error(&stderr) {
            return Err(format!("swiftc: {error}"));
        }
        if !self.has_units() {
            return Err(format!("swiftc indexed nothing: {}", first_errors(&stderr)));
        }
        *lock(&self.stamps) = stamps(&files);
        std::fs::write(self.dir.join("settings.json"), self.settings_text())
            .and_then(|()| {
                let text = stamps_text(&lock(&self.stamps));
                std::fs::write(self.dir.join("stamps.json"), text)
            })
            .map_err(|e| format!("{}: {e}", self.dir.display()))?;
        self.clean(&o);
        Ok(())
    }

    /// Re-indexes the given files, at most `jobs` swiftc at a time; returns the files that
    /// were done and, when the rest could not be, why.
    fn reindex(
        &self,
        work: &[PathBuf],
        files: &[PathBuf],
        deadline: Instant,
    ) -> (Vec<PathBuf>, Option<String>) {
        let o = self.dir.join("o");
        if let Err(e) = std::fs::create_dir_all(&o) {
            return (Vec::new(), Some(format!("{}: {e}", o.display())));
        }
        let inputs = match self.inputs(&o, files) {
            Ok(inputs) => inputs,
            Err(why) => return (Vec::new(), Some(why)),
        };
        let mut waiting: Vec<PathBuf> = work.to_vec();
        waiting.reverse();
        let mut running: Vec<Running> = Vec::new();
        let mut done = Vec::new();
        let mut problem: Option<String> = None;
        let mut n = 0;
        while problem.is_none() && !(waiting.is_empty() && running.is_empty()) {
            while problem.is_none() && running.len() < self.jobs && !waiting.is_empty() {
                if Instant::now() >= deadline {
                    problem = Some(format!(
                        "{} Swift file(s) still to index; call again",
                        waiting.len() + running.len()
                    ));
                    break;
                }
                let Some(file) = waiting.pop() else { break };
                n += 1;
                let object = o.join(format!("one-{n}.o"));
                let mut cmd = self.command();
                cmd.args(["-index-file", "-index-file-path"])
                    .arg(&file)
                    .arg("-o")
                    .arg(&object)
                    .args(&inputs);
                match Running::spawn(cmd, file, object) {
                    Ok(job) => running.push(job),
                    Err(why) => problem = Some(why),
                }
            }
            let mut i = 0;
            while i < running.len() {
                match running[i].poll(&self.cancel) {
                    Some(Ok((status, stderr))) => {
                        let job = running.swap_remove(i);
                        let _ = std::fs::remove_file(&job.object);
                        if let Some(signal) = killed(&status) {
                            problem = Some(format!(
                                "{}: swiftc exited with signal {signal}: {}",
                                job.file.display(),
                                first_errors(&stderr)
                            ));
                        } else if let Some(error) = toolchain_error(&stderr) {
                            problem = Some(format!("swiftc: {error}"));
                        } else {
                            done.push(job.file);
                        }
                    }
                    Some(Err(why)) => {
                        let job = running.swap_remove(i);
                        let _ = std::fs::remove_file(&job.object);
                        problem = Some(why);
                    }
                    None => i += 1,
                }
            }
            if problem.is_some() {
                for job in &mut running {
                    kill_tree(&mut job.child);
                    let _ = job.stderr.take().map(JoinHandle::join);
                    let _ = std::fs::remove_file(&job.object);
                }
                break;
            }
            if !running.is_empty() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.clean(&o);
        (done, problem)
    }

    /// The files as swiftc takes them: on the command line, or in a response file when
    /// that would be too long.
    fn inputs(&self, o: &Path, files: &[PathBuf]) -> Result<Vec<String>, String> {
        let total: usize = files.iter().map(|f| f.as_os_str().len() + 3).sum();
        if total <= 200_000 {
            return Ok(files
                .iter()
                .map(|f| f.to_string_lossy().into_owned())
                .collect());
        }
        let list = o.join("files.txt");
        let mut text = String::new();
        for file in files {
            text.push('"');
            text.push_str(
                &file
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\""),
            );
            text.push_str("\"\n");
        }
        std::fs::write(&list, text).map_err(|e| format!("{}: {e}", list.display()))?;
        Ok(vec![format!("@{}", list.display())])
    }

    fn clean(&self, o: &Path) {
        if let Ok(entries) = std::fs::read_dir(o) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_file()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-tmp")
                .join(format!(
                    "{}-{}-{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, AtomicOrdering::Relaxed)
                ));
            std::fs::create_dir_all(&p).unwrap();
            Self(std::fs::canonicalize(&p).unwrap())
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

    #[test]
    fn roots() {
        let t = Temp::new();
        let session = t.0.clone();
        // A package the server reads itself.
        let a = t.write("pkg/Sources/App/a.swift", "");
        t.write("pkg/Package.swift", "// swift-tools-version:5.9\n");
        assert_eq!(root(&a, &session), t.0.join("pkg"));
        // The file's own folder when nothing above says otherwise.
        let b = t.write("loose/crates/capture/helper/main.swift", "");
        assert_eq!(root(&b, &session), t.0.join("loose/crates/capture/helper"));
        assert_eq!(
            root(&t.0.join("loose/crates/capture/helper"), &session),
            t.0.join("loose/crates/capture/helper")
        );
        // XcodeGen, Xcode, and a database or build server someone keeps in the project.
        let c = t.write("gen/ios/App/c.swift", "");
        t.write("gen/project.yml", "name: Gen\n");
        assert_eq!(root(&c, &session), t.0.join("gen"));
        let d = t.write("xc/src/d.swift", "");
        std::fs::create_dir_all(t.0.join("xc/App.xcodeproj")).unwrap();
        assert_eq!(root(&d, &session), t.0.join("xc"));
        let e = t.write("db/src/e.swift", "");
        t.write("db/compile_commands.json", "[]");
        assert_eq!(root(&e, &session), t.0.join("db"));
        // Nothing above a git root counts, and the nearest project file wins.
        let f = t.write("git/sub/f.swift", "");
        std::fs::create_dir_all(t.0.join("git/.git")).unwrap();
        t.write("Package.swift", "// swift-tools-version:5.9\n");
        assert_eq!(root(&f, &session), t.0.join("git/sub"));
        t.write("git/sub/buildServer.json", "{}");
        assert_eq!(root(&f, &session), t.0.join("git/sub"));
        t.write("git/buildServer.json", "{}");
        assert_eq!(root(&f, &session), t.0.join("git/sub"));
    }

    #[test]
    fn scan_skips_output_and_dependencies() {
        let t = Temp::new();
        for path in [
            "r/a.swift",
            "r/b.txt",
            "r/Pods/Pod.swift",
            "r/.build/b.swift",
            "r/.swiftpm/c.swift",
            "r/App.xcodeproj/x.swift",
            "r/App.xcworkspace/y.swift",
            "r/DerivedData/d.swift",
            "r/build/o.swift",
            "r/node_modules/n.swift",
            "r/nested/Package.swift",
            "r/nested/n.swift",
            "r/deep/deeper/deepest/c.swift",
        ] {
            t.write(path, "");
        }
        let found = scan(&t.0.join("r"));
        let names: Vec<String> = found
            .iter()
            .map(|p| p.strip_prefix(&t.0).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["r/a.swift", "r/deep/deeper/deepest/c.swift"]);
    }

    #[test]
    fn uikit_imports() {
        assert!(imports_uikit("import Foundation\n  import UIKit\n"));
        assert!(imports_uikit("import UIKit.UIColor\n"));
        assert!(!imports_uikit("import SwiftUI\n// import UIKit\n"));
        assert!(!imports_uikit(""));
    }

    #[test]
    fn project_yml_values() {
        let project = project_yml(
            "name: ThemeMobile\n\
             options:\n\
             \x20 deploymentTarget:\n\
             \x20   iOS: \"18.0\"\n\
             \x20   macOS: \"13.0\"\n\
             settings:\n\
             \x20 base:\n\
             \x20   SWIFT_VERSION: 6.0\n\
             targets:\n\
             \x20 ThemeMobile:\n\
             \x20   type: application\n\
             \x20   platform: iOS\n\
             \x20 ThemeMobileTests:\n\
             \x20   type: bundle.unit-test\n",
        );
        assert_eq!(project.name.as_deref(), Some("ThemeMobile"));
        assert_eq!(
            project.deployments,
            [("iOS", "18.0".to_owned()), ("macOS", "13.0".to_owned())]
        );
        assert_eq!(project.swift_version.as_deref(), Some("6.0"));
        assert_eq!(project.app_target.as_deref(), Some("ThemeMobile"));
        // A build setting wins over options, and the target name comes from the app target.
        let project = project_yml(
            "name: 'My App' # the product\n\
             settings:\n\
             \x20 base:\n\
             \x20   IPHONEOS_DEPLOYMENT_TARGET: 16.4\n\
             targets:\n\
             \x20 Tests:\n\
             \x20   type: bundle.unit-test\n\
             \x20 App:\n\
             \x20   type: application\n",
        );
        assert_eq!(project.name.as_deref(), Some("My App"));
        assert_eq!(project.deployments, [("iOS", "16.4".to_owned())]);
        assert_eq!(project.app_target.as_deref(), Some("App"));
        assert_eq!(project.swift_version, None);
        assert_eq!(
            project_yml("targets:\n  A:\n    type: framework\n"),
            Project::default()
        );
    }

    #[test]
    fn pbxproj_values() {
        let project = pbxproj(
            "// !$*UTF8*$!\n\
             {\n\
             \x20 IPHONEOS_DEPLOYMENT_TARGET = 16.4;\n\
             \x20 SWIFT_VERSION = 5.0;\n\
             \x20 MACOSX_DEPLOYMENT_TARGET = 13.0;\n\
             /* Begin PBXNativeTarget section */\n\
             \x20   AA /* App */ = {\n\
             \x20     isa = PBXNativeTarget;\n\
             \x20     name = App;\n\
             \x20     productType = \"com.apple.product-type.application\";\n\
             \x20   };\n\
             \x20   BB /* AppTests */ = {\n\
             \x20     isa = PBXNativeTarget;\n\
             \x20     name = AppTests;\n\
             \x20     productType = \"com.apple.product-type.bundle.unit-test\";\n\
             \x20   };\n\
             /* End PBXNativeTarget section */\n\
             }\n",
        );
        assert_eq!(
            project.deployments,
            [("iOS", "16.4".to_owned()), ("macOS", "13.0".to_owned())]
        );
        assert_eq!(project.swift_version.as_deref(), Some("5.0"));
        assert_eq!(project.app_target.as_deref(), Some("App"));
        assert_eq!(pbxproj("/* nothing */\n"), Project::default());
    }

    #[test]
    fn module_names() {
        assert_eq!(module_name("ThemeMobile"), "ThemeMobile");
        assert_eq!(module_name("My App 2"), "My_App_2");
        assert_eq!(module_name("Theme-Mobile\t+"), "Theme_Mobile");
        assert_eq!(module_name("2App"), "_2App");
        assert_eq!(module_name("..."), "Main");
        assert_eq!(module_name("  "), "Main");
        assert_eq!(module_name("class"), "class_");
        assert_eq!(module_name("enum"), "enum_");
    }

    #[test]
    fn targets_and_versions() {
        assert_eq!(
            triple("arm64", Sdk::Simulator, "18.0"),
            "arm64-apple-ios18.0-simulator"
        );
        assert_eq!(
            triple("x86_64", Sdk::Simulator, "26.3.1"),
            "x86_64-apple-ios26.3-simulator"
        );
        assert_eq!(
            triple("arm64", Sdk::Macosx, "15.3"),
            "arm64-apple-macosx15.3"
        );
        assert_eq!(swift_version("6.0").as_deref(), Some("6"));
        assert_eq!(swift_version(" 6 ").as_deref(), Some("6"));
        assert_eq!(swift_version("5.9").as_deref(), Some("5.9"));
        assert_eq!(swift_version("4.2.1"), None);
        assert_eq!(swift_version(""), None);
    }

    #[test]
    fn arguments_and_database() {
        let settings = Settings {
            sdk: Sdk::Simulator,
            deployment: "18.0".to_owned(),
            swift_version: Some("6".to_owned()),
            module: "ThemeMobile".to_owned(),
        };
        let args = arguments(&settings, "/SDK", "/PLAT", Path::new("/X/store"));
        assert_eq!(args[0], "swiftc");
        assert_eq!(args[1..5], ["-module-name", "ThemeMobile", "-sdk", "/SDK"]);
        assert_eq!(args[6], format!("{}-apple-ios18.0-simulator", arch()));
        assert!(args.windows(2).any(|w| w == ["-swift-version", "6"]));
        assert_eq!(
            args[args.len() - 7..],
            [
                "-enable-testing",
                "-F",
                "/PLAT/Developer/Library/Frameworks",
                "-I",
                "/PLAT/Developer/usr/lib",
                "-index-store-path",
                "/X/store",
            ]
        );
        let bare = Settings {
            swift_version: None,
            ..settings.clone()
        };
        assert!(
            !arguments(&bare, "/SDK", "/PLAT", Path::new("/X/store"))
                .iter()
                .any(|a| a == "-swift-version")
        );

        let files = vec![PathBuf::from("/p/a.swift"), PathBuf::from("/p/b.swift")];
        let text = database(Path::new("/X"), &files, &args);
        let Ok(Value::Arr(entries)) = json::parse(&text) else {
            panic!("not a JSON array: {text}");
        };
        assert_eq!(entries.len(), 2);
        for (entry, file) in entries.iter().zip(&files) {
            assert_eq!(entry.str_at("directory"), Some("/X"));
            assert_eq!(entry.str_at("file"), file.to_str());
            let Some(list) = entry.get("arguments").and_then(Value::as_array) else {
                panic!("no arguments: {entry:?}");
            };
            let names: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
            let expected: Vec<String> = args
                .iter()
                .cloned()
                .chain(files.iter().map(|f| f.to_string_lossy().into_owned()))
                .collect();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn stamps_round_trip() {
        let mut stamps: Stamps = HashMap::new();
        stamps.insert(
            PathBuf::from("/p/a.swift"),
            (
                SystemTime::UNIX_EPOCH + Duration::new(1_700_000_005, 123),
                42,
            ),
        );
        stamps.insert(
            PathBuf::from("/p/Ü/b.swift"),
            (SystemTime::UNIX_EPOCH + Duration::new(5, 0), 0),
        );
        assert_eq!(parse_stamps(&stamps_text(&stamps)), stamps);
        assert!(parse_stamps("{\"/p/a.swift\": [1, 2]}").is_empty());
        assert!(parse_stamps("not json").is_empty());
        assert_ne!(hash(Path::new("/p/a")), hash(Path::new("/p/b")));
    }

    #[test]
    fn swiftc_errors() {
        assert_eq!(
            first_errors(
                "/a.swift:1:1: error: bad\n/a.swift:2:1: error: worse\n/a.swift:3:1: error: worst\n"
            ),
            "/a.swift:1:1: error: bad | /a.swift:2:1: error: worse"
        );
        assert_eq!(first_errors("warning: only\n"), "warning: only");
        assert_eq!(first_errors(""), "no output");
        assert_eq!(
            toolchain_error("xcrun: error: unable to find utility \"swiftc\"\n"),
            Some("xcrun: error: unable to find utility \"swiftc\"".to_owned())
        );
        assert_eq!(
            toolchain_error("/a/b.swift:3:8: error: no such module 'FluidAudio'\n"),
            None
        );
        assert_eq!(
            toolchain_error("error: unable to load standard library\n"),
            Some("error: unable to load standard library".to_owned())
        );
        assert_eq!(toolchain_error(""), None);
    }
}

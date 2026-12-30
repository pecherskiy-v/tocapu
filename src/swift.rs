//! Swift without Package.swift (an Xcode or XcodeGen project, or loose files) gives
//! sourcekit-lsp nothing to work from: it compiles each file alone and answers "0
//! references". tocapu writes a compilation database for the whole tree, indexes it with
//! swiftc into a folder under its home, and starts sourcekit-lsp there (measured: an
//! absolute `compilationDatabase.searchPaths` into the project did not work; opening the
//! folder with the database did). The project itself is not written to.
//!
//! Targets that share sources or use each other go into one module, named after the app
//! target, so a shared source has one USR and `import AppModule` in a test is harmless;
//! targets that have nothing to do with each other are modules of their own (xcode.rs). After
//! a change that other files can see, swiftc's incremental build finds the files that depend
//! on it, whose references would name a declaration that is gone (measured: one more
//! parameter gives a function another USR, and its unchanged callers keep the old one). Errors in the sources
//! (a missing third-party module) do not stop the indexing; a toolchain that produces no
//! index at all does, and then `references` and `rename` are refused with the reason.
//!
//! What the project says is read for two things only, the Swift version and the deployment
//! target, each taken as digits and dots or not at all; the names of its files go to swiftc
//! as single arguments, or quoted in a response file that holds no name its tokenizer would
//! cut. A build server the project names (`buildServer.json`, `.bsp/*.json`) is started by
//! sourcekit-lsp without asking (measured), so the server runs in tocapu's index folder,
//! where it sees none of the project's, unless `swift.use_build_server = true` (§6.4).

use crate::json::{self, Value};
use crate::xcode::{Group, Layout, Objects, Source, Target, interface, layout};
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};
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
/// The shim that finds the toolchain the user selected (`xcode-select`, `DEVELOPER_DIR`):
/// never an `xcrun` that `PATH` names in a project.
const XCRUN: &str = if cfg!(target_os = "macos") {
    "/usr/bin/xcrun"
} else {
    "xcrun"
};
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
/// project, else that git root (the session's without one): loose files are a project too, and
/// those in the folders beside may use them.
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
    let nearest = loop {
        if READ_BY_SERVER.iter().any(|m| dir.join(m).is_file()) {
            return dir;
        }
        if xcode_project(&dir) {
            break Some(dir);
        }
        if dir == stop {
            break None;
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => return start,
        }
    };
    // A project may have sources beside its folder (`../Shared`): then the root of both is
    // the folder above them, or a use on the one side is not seen from the other.
    let mut widest = nearest.clone();
    for project in projects_below(&stop) {
        let outside = outside(&project, &stop);
        let covers = nearest.as_ref() == Some(&project)
            || outside.iter().any(|source| file.starts_with(source));
        if outside.is_empty() || !covers {
            continue;
        }
        let above = project
            .ancestors()
            .find(|dir| outside.iter().all(|source| source.starts_with(dir)));
        if let Some(above) = above
            && above.starts_with(&stop)
            && widest.as_ref().is_none_or(|w| w.starts_with(above))
        {
            widest = Some(above.to_path_buf());
        }
    }
    widest.unwrap_or(stop)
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

/// Every `.swift` file under `dir`, in a stable order; projects below it are left out but
/// for those in `with`.
pub fn scan(dir: &Path, with: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, with: &[PathBuf], out: &mut Vec<PathBuf>) {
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
            } else if kind.is_dir()
                && !skipped(&path, entry.file_name().to_string_lossy().as_ref(), with)
            {
                walk(&path, with, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, with, &mut out);
    out.sort();
    out
}

fn skipped(path: &Path, name: &str, with: &[PathBuf]) -> bool {
    name.starts_with('.')
        || SKIP.contains(&name)
        || path
            .extension()
            .is_some_and(|e| e == "xcodeproj" || e == "xcworkspace")
        || READ_BY_SERVER.iter().any(|m| path.join(m).is_file())
        || xcode_project(path) && !with.iter().any(|dir| dir == path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    pub targets: Vec<Target>,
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

/// A version as digits and dots (`6`, `5.9`, `18.0`): what a project file names goes into
/// `-swift-version` and `-target` as it is, so nothing else may be in it.
fn numeric(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 16
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn deployment(version: &str, platform: &'static str) -> Option<(&'static str, String)> {
    let version = version.trim();
    numeric(version).then(|| (platform, version.to_owned()))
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
        let starts: Vec<usize> = (0..targets.len())
            .filter(|&i| targets[i].0 == indent)
            .collect();
        for (n, &at) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(targets.len());
            if let Some(name) = targets[at].1.strip_suffix(':').and_then(plain) {
                let body = &targets[at + 1..end];
                project.targets.push(Target {
                    name: name.to_owned(),
                    kind: value(body, "type").unwrap_or("").to_owned(),
                    dir: String::new(),
                    sources: sources(body),
                    needs: items(body, "dependencies", "target"),
                });
            }
        }
    }
    project
}

/// A name or path as YAML has it: quoted, or up to a comment, spaces included.
fn plain(text: &str) -> Option<&str> {
    let text = text.trim();
    if text.starts_with(['"', '\'']) {
        return scalar(text);
    }
    let text = text.split(" #").next()?.trim();
    (!text.is_empty() && !text.starts_with('#')).then_some(text)
}

/// The entries of the list `key` directly in `lines` (a target of project.yml): plain ones,
/// and the `field` of those that are maps. Also `key: one` and `key: [one, two]`.
fn items(lines: &[(usize, &str)], key: &str, field: &str) -> Vec<String> {
    let Some(&(indent, _)) = lines.first() else {
        return Vec::new();
    };
    let Some((at, rest)) = lines.iter().enumerate().find_map(|(i, (n, text))| {
        let rest = text.strip_prefix(key)?.strip_prefix(':')?;
        (*n == indent).then_some((i, rest.trim()))
    }) else {
        return Vec::new();
    };
    let own = |text: &str| plain(text).map(str::to_owned);
    if let Some(list) = rest.strip_prefix('[') {
        let list = list.split(']').next().unwrap_or("");
        return list.split(',').filter_map(own).collect();
    }
    if let Some(one) = own(rest) {
        return vec![one];
    }
    let mut out = Vec::new();
    // The indentation of the dashes, and of the fields behind them.
    let mut dash = None;
    let mut fields = 0;
    for (n, text) in &lines[at + 1..] {
        let item = text
            .strip_prefix('-')
            .filter(|t| t.starts_with(' ') || t.is_empty());
        if *n < indent || *n == indent && item.is_none() {
            break;
        }
        let named = |text: &str| own(text.strip_prefix(field)?.strip_prefix(':')?);
        match item {
            Some(item) if *dash.get_or_insert(*n) == *n => {
                let entry = item.trim_start();
                fields = n + text.len() - entry.len();
                let map = entry.split_once(':').is_some_and(|(k, v)| {
                    (v.is_empty() || v.starts_with(' ')) && !k.starts_with(['"', '\''])
                });
                out.extend(if map { named(entry) } else { own(entry) });
            }
            _ if *n == fields => out.extend(named(text)),
            _ => {}
        }
    }
    out
}

/// The `sources` of a target: plain paths, and maps with a `path` and what of it is left out.
fn sources(target: &[(usize, &str)]) -> Vec<Source> {
    let Some(&(indent, _)) = target.first() else {
        return Vec::new();
    };
    let at = target.iter().position(|(n, text)| {
        *n == indent
            && text
                .strip_prefix("sources:")
                .is_some_and(|rest| plain(rest).is_none())
    });
    let Some(at) = at else {
        return items(target, "sources", "path")
            .iter()
            .map(|path| path.as_str().into())
            .collect();
    };
    let dashed = |text: &str| text == "-" || text.starts_with("- ");
    let list: Vec<(usize, &str)> = target[at + 1..]
        .iter()
        .take_while(|(n, text)| *n > indent || *n == indent && dashed(text))
        .copied()
        .collect();
    let Some(&(dash, first)) = list.first() else {
        return Vec::new();
    };
    // Each entry on its own, its first line as deep as the ones below it.
    let mut entries: Vec<Vec<(usize, &str)>> = Vec::new();
    for (n, text) in list {
        if n == dash && dashed(text) {
            let entry = text[1..].trim_start();
            entries.push(vec![(n + text.len() - entry.len(), entry)]);
        } else if n == dash && entries.is_empty() || !dashed(first) {
            // One map instead of a list.
            match entries.first_mut() {
                Some(entry) => entry.push((n, text)),
                None => entries.push(vec![(n, text)]),
            }
        } else if let Some(entry) = entries.last_mut() {
            entry.push((n, text));
        }
    }
    entries
        .iter()
        .filter_map(|entry| {
            let (deep, first) = *entry.first()?;
            let is_map = first.split_once(':').is_some_and(|(k, v)| {
                (v.is_empty() || v.starts_with(' ')) && !k.starts_with(['"', '\''])
            });
            if !is_map {
                return plain(first).map(Source::from);
            }
            let field = |key: &str| {
                entry.iter().find_map(|(n, text)| {
                    let rest = text.strip_prefix(key)?.strip_prefix(':')?;
                    (*n == deep).then_some(rest)
                })
            };
            Some(Source {
                path: plain(field("path")?)?.to_owned(),
                includes: items(entry, "includes", ""),
                excludes: items(entry, "excludes", ""),
                without: Vec::new(),
                idle: field("buildPhase").is_some_and(|phase| plain(phase) != Some("sources")),
            })
        })
        .collect()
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
    if let Some(objects) = Objects::parse(text) {
        project.targets = objects.targets();
        project.app_target = project
            .targets
            .iter()
            .find(|t| t.kind == "application")
            .map(|t| t.name.clone());
    }
    project
}

/// The module name: the target's, else the folder's, made an identifier of ASCII letters,
/// digits and underscores; the name goes to swiftc as `-module-name`, so nothing else of it
/// is kept.
pub fn module_name(name: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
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

/// `-swift-version` takes `6`, not the `6.0` a project file names; anything but digits
/// and dots (`6.0 @file`, `-x`) is no version.
pub fn swift_version(version: &str) -> Option<String> {
    let version = version.trim();
    let mut parts = version.split('.');
    if !numeric(version) {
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
        "-I".to_owned(),
        store
            .with_file_name("modules")
            .to_string_lossy()
            .into_owned(),
        "-index-store-path".to_owned(),
        store.to_string_lossy().into_owned(),
    ]);
    args
}

/// The compilation database: each file with the names of the files compiled with it, given
/// as one response file per group (a list in every entry grew with the square of the files:
/// 126 MB for 1,000). `lists` are the arguments that name the files of each group.
pub fn database(dir: &Path, views: &[Group], lists: &[Vec<String>], args: &[String]) -> String {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for (group, list) in views.iter().zip(lists) {
        let arguments: Vec<Value> = in_module(args, &group.module)
            .into_iter()
            .chain(list.iter().cloned())
            .map(Value::Str)
            .collect();
        for file in &group.files {
            // The first target with a file is the one it is shown in.
            if seen.insert(file) {
                entries.push(obj(vec![
                    ("directory", s(&dir.to_string_lossy())),
                    ("file", s(&file.to_string_lossy())),
                    ("arguments", array(arguments.clone())),
                ]));
            }
        }
    }
    json::to_string(&Value::Arr(entries))
}
/// `arguments` for another module.
fn in_module(args: &[String], module: &str) -> Vec<String> {
    let mut args = args.to_vec();
    if let Some(at) = args.iter().position(|a| a == "-module-name") {
        args[at + 1] = module.to_owned();
    }
    args
}

fn xcrun(sdk: Sdk, flag: &str) -> Result<String, String> {
    let out = Command::new(XCRUN)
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

/// `--show-sdk-path` and `--show-sdk-platform-path`: an absolute path of a folder that
/// exists. What a toolchain prints is passed on only in that form.
fn xcrun_dir(sdk: Sdk, flag: &str) -> Result<PathBuf, String> {
    let text = xcrun(sdk, flag)?;
    let path = PathBuf::from(&text);
    if !path.is_absolute() || !path.is_dir() {
        return Err(format!(
            "xcrun --sdk {} {flag} names no folder of this machine: {text}",
            sdk.name()
        ));
    }
    Ok(path)
}

/// `--show-sdk-version`: digits and dots, the default deployment target.
fn xcrun_version(sdk: Sdk) -> Result<String, String> {
    let text = xcrun(sdk, "--show-sdk-version")?;
    if !numeric(&text) {
        return Err(format!(
            "xcrun --sdk {} --show-sdk-version printed no version: {text}",
            sdk.name()
        ));
    }
    Ok(text)
}

/// `xcrun --find swiftc`: an absolute path of a file that exists.
fn swiftc_path() -> Result<PathBuf, String> {
    let out = Command::new(XCRUN)
        .args(["--find", "swiftc"])
        .output()
        .map_err(|e| format!("xcrun: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || text.is_empty() {
        return Err(
            "xcrun --find swiftc found no Swift compiler in the active toolchain (xcode-select -p)"
                .to_owned(),
        );
    }
    let path = PathBuf::from(&text);
    if !path.is_absolute() || !path.is_file() {
        return Err(format!(
            "xcrun --find swiftc names no file of this machine: {text}"
        ));
    }
    Ok(path)
}

/// The text of a file of the project, as tocapu reads it (tools::project_text): a regular
/// file below the root, at most 8 MB.
fn read(root: &Path, file: &Path) -> Option<String> {
    crate::tools::project_text(root, file).ok()
}

/// The project file of a folder: `project.yml`, else that of the first `*.xcodeproj`.
fn project_file(root: &Path) -> Option<PathBuf> {
    let yml = root.join("project.yml");
    if yml.is_file() {
        return Some(yml);
    }
    let mut projects: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "xcodeproj"))
        .map(|p| p.join("project.pbxproj"))
        .filter(|p| p.is_file())
        .collect();
    projects.sort();
    projects.into_iter().next()
}
type Stat = Option<(SystemTime, u64)>;
fn stat(file: &Path) -> Stat {
    let meta = std::fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
/// What the project file of a folder says. It is asked for with every call, and the file of
/// a large project has megabytes: it is read again only when it changed.
fn project(root: &Path) -> Arc<Project> {
    type Known = HashMap<PathBuf, (Stat, Arc<Project>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let Some(file) = project_file(root) else {
        return Arc::default();
    };
    let now = stat(&file);
    if let Some((then, project)) = lock(&KNOWN).as_ref().and_then(|k| k.get(&file))
        && *then == now
    {
        return project.clone();
    }
    let project = Arc::new(match read(root, &file) {
        Some(text) if file.ends_with("project.yml") => project_yml(&text),
        Some(text) => pbxproj(&text),
        None => Project::default(),
    });
    let mut known = lock(&KNOWN);
    let known = known.get_or_insert_default();
    if known.len() >= 64 {
        known.clear();
    }
    known.insert(file, (now, project.clone()));
    project
}

/// The folders below `top`, itself included, with an Xcode or XcodeGen project. Every folder
/// is walked, so the answer is kept for 20 times as long as that took.
fn projects_below(top: &Path) -> Vec<PathBuf> {
    type Known = HashMap<PathBuf, (Instant, Duration, Vec<PathBuf>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    if let Some((at, took, found)) = lock(&KNOWN).as_ref().and_then(|k| k.get(top))
        && at.elapsed() < *took * 20
    {
        return found.clone();
    }
    let start = Instant::now();
    let mut found = Vec::new();
    let mut folders = vec![top.to_path_buf()];
    while let Some(dir) = folders.pop() {
        if xcode_project(&dir) {
            found.push(dir.clone());
        }
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.file_type().is_ok_and(|k| k.is_dir())
                && !name.starts_with('.')
                && !SKIP.contains(&name.as_ref())
                && !name.ends_with(".xcodeproj")
                && !name.ends_with(".xcworkspace")
            {
                folders.push(entry.path());
            }
        }
    }
    found.sort();
    lock(&KNOWN).get_or_insert_default().insert(
        top.to_path_buf(),
        (Instant::now(), start.elapsed(), found.clone()),
    );
    found
}
/// The sources a project in `dir` has outside of it (`../Shared`), below `top`, which is a
/// folder above it; not those of a package or another project the server reads itself.
fn outside(dir: &Path, top: &Path) -> Vec<PathBuf> {
    let read_by_server = |path: &Path| {
        path.ancestors()
            .take_while(|p| p.starts_with(top))
            .any(|p| READ_BY_SERVER.iter().any(|m| p.join(m).is_file()))
    };
    let project = project(dir);
    let sources = project.targets.iter().flat_map(|t| &t.sources);
    let found: BTreeSet<PathBuf> = sources
        .filter(|s| s.path.contains("..") && !s.idle)
        .map(|s| crate::xcode::below(dir, &s.path))
        .filter(|p| p.starts_with(top) && !p.starts_with(dir))
        .filter(|p| p.exists() && !read_by_server(p))
        .collect();
    found.into_iter().collect()
}
/// The projects that make up the root `root`: its own, and those below it that have sources
/// outside of their folders.
fn projects(root: &Path) -> Vec<PathBuf> {
    projects_below(root)
        .into_iter()
        .filter(|dir| dir == root || !outside(dir, root).is_empty())
        .collect()
}
/// The targets of all projects of `root`.
fn targets(root: &Path, projects: &[PathBuf]) -> Vec<Target> {
    let mut out = Vec::new();
    for dir in projects {
        let name = dir.strip_prefix(root).unwrap_or(dir).to_string_lossy();
        for target in &project(dir).targets {
            out.push(Target {
                dir: name.clone().into_owned(),
                ..target.clone()
            });
        }
    }
    out
}

fn settings(root: &Path, projects: &[PathBuf], files: &[PathBuf]) -> Result<Settings, String> {
    let project = projects
        .first()
        .map_or_else(|| project(root), |dir| project(dir));
    let sdk = if files
        .iter()
        .any(|f| read(root, f).is_some_and(|t| imports_uikit(&t)))
    {
        Sdk::Simulator
    } else {
        Sdk::Macosx
    };
    // The target of the platform the sources need, else the first one named; none is that
    // of the SDK (`Index::resolve`).
    let deployment = project
        .deployments
        .iter()
        .find(|(platform, _)| *platform == sdk.platform())
        .or(project.deployments.first())
        .map_or(String::new(), |(_, version)| version.clone());
    let named = project.app_target.clone().or(project.name.clone());
    let module = named.unwrap_or_else(|| {
        root.file_name()
            .map_or("Main".to_owned(), |n| n.to_string_lossy().into_owned())
    });
    Ok(Settings {
        sdk,
        deployment,
        swift_version: project.swift_version.as_deref().and_then(swift_version),
        module: module_name(&module),
    })
}

/// What the index last saw of a file: modification time, length, and `interface` of its text
/// (0 where that is not known).
type Stamp = (SystemTime, u64, u64);
type Stamps = HashMap<PathBuf, Stamp>;

/// The stamps of the files now; the text is read again only where `before` has another one.
fn stamps(root: &Path, files: &[PathBuf], before: &Stamps) -> Stamps {
    files
        .iter()
        .filter_map(|file| {
            let meta = std::fs::metadata(file).ok()?;
            let (time, len) = (meta.modified().ok()?, meta.len());
            let seen = before
                .get(file)
                .filter(|(t, l, _)| (*t, *l) == (time, len))
                .map(|s| s.2)
                .unwrap_or_else(|| read(root, file).and_then(|t| interface(&t)).unwrap_or(0));
            Some((file.clone(), (time, len, seen)))
        })
        .collect()
}

fn stamps_text(stamps: &Stamps) -> String {
    let entries: Vec<(String, Value)> = stamps
        .iter()
        .map(|(file, (time, len, seen))| {
            let since = time
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default();
            (
                file.to_string_lossy().into_owned(),
                Value::Arr(vec![
                    Value::Num(since.as_secs() as f64),
                    Value::Num(f64::from(since.subsec_nanos())),
                    Value::Num(*len as f64),
                    // A number here holds 53 bits only.
                    s(&format!("{seen:x}")),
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
            let [
                Value::Num(secs),
                Value::Num(nanos),
                Value::Num(len),
                Value::Str(seen),
            ] = stamp.as_array()?
            else {
                return None;
            };
            let time = SystemTime::UNIX_EPOCH + Duration::new(*secs as u64, *nanos as u32);
            let seen = u64::from_str_radix(seen, 16).ok()?;
            Some((PathBuf::from(file), (time, *len as u64, seen)))
        })
        .collect()
}

pub fn hash_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, b| {
        (hash ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}
fn hash(path: &Path) -> u64 {
    hash_bytes(path.to_string_lossy().as_bytes())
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
    fn spawn(cmd: Command) -> Result<Self, String> {
        let (child, stderr) = prepare(cmd)?;
        Ok(Self {
            child,
            stderr: Some(stderr),
        })
    }
    fn kill(&mut self) {
        kill_tree(&mut self.child);
        let _ = self.stderr.take().map(JoinHandle::join);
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
                    self.kill();
                    Some(Err(STOPPED.to_owned()))
                } else {
                    None
                }
            }
            Err(e) => {
                self.kill();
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
    let mut job = Running::spawn(cmd)?;
    loop {
        if let Some(result) = job.poll(cancel) {
            return result;
        }
        if Instant::now() >= deadline {
            job.kill();
            return Err("swiftc did not end within 10 minutes".to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What swiftc's response-file tokenizer keeps as one quoted name: no quote, no backslash
/// (which it cannot escape there), no control character (a newline ends the name).
fn response_file_name(name: &str) -> bool {
    !name
        .chars()
        .any(|c| c == '"' || c == '\\' || c.is_control())
}

/// The index of one Swift project: its folder under the home, the files it covers, and
/// what the last build did.
pub struct Index {
    root: PathBuf,
    dir: PathBuf,
    swiftc: Mutex<PathBuf>,
    /// The compiler arguments every file shares (`swiftc` included, as the database names them).
    args: Mutex<Vec<String>>,
    /// What `args` were made of: the files and the project files then.
    made_of: Mutex<u64>,
    /// What xcrun said of an SDK: its version, its path, that of its platform.
    sdks: Mutex<HashMap<Sdk, (String, PathBuf, PathBuf)>>,
    jobs: usize,
    stamps: Mutex<Stamps>,
    /// Why the index could not be built; `None` when it exists.
    outcome: Mutex<Option<String>>,
    retry_at: Mutex<Instant>,
    /// The modules built target by target: together they declare one name twice.
    split: Mutex<BTreeSet<String>>,
    runs: Mutex<Runs>,
    ran: Condvar,
    /// Held from the look at the folder to the write of the database, so that an older look
    /// does not overwrite a newer one.
    writing: Mutex<()>,
    /// The database changed since the server was last told.
    database_changed: AtomicBool,
    /// Units were written since the server last read them; it imports them in the
    /// background, so answers right after that are partial until it is done.
    fresh: AtomicBool,
    /// Shared with the start that began this index, so that one signal ends both.
    cancel: Arc<AtomicBool>,
}

/// The updates of an index, one at a time, each on a thread of its own: a call that waits for
/// one can give up at its deadline, and the update goes on.
#[derive(Default)]
struct Runs {
    running: bool,
    begun: u64,
    since: Option<Instant>,
    ended: u64,
    result: Option<Result<(), String>>,
}

/// What names a build server (BSP) in `dir`: a `buildServer.json`, or a `.bsp` folder with a
/// JSON file in it. Measured on sourcekit-lsp: the first is started without a word, the
/// second after a request for trust, which tocapu answers with none; both are found in the
/// folder of the opened file and above, up to the workspace, and nowhere else.
fn build_server_in(dir: &Path) -> Option<PathBuf> {
    let file = dir.join("buildServer.json");
    if file.is_file() {
        return Some(file);
    }
    let bsp = dir.join(".bsp");
    std::fs::read_dir(&bsp)
        .is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "json"))
        })
        .then_some(bsp)
}
/// The first build server the project names: in its root, or below it in every folder
/// sourcekit-lsp would search for an opened file, which is every folder a file of the
/// project can be opened from, hidden and output folders included (measured: a
/// `buildServer.json` in `build/x`, `Pods/x`, `node_modules/x` or `.hidden/x` is started
/// when a file there is opened). A folder with a project file of its own is not walked
/// into: a file of it gets that folder as its root (`root`), and `Index::start` looks
/// there. Bundles are not folders files are opened from.
pub fn build_server(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, top: bool, found: &mut Option<PathBuf>) {
        if !top && READ_BY_SERVER.iter().any(|m| dir.join(m).is_file()) {
            return;
        }
        if let Some(file) = build_server_in(dir) {
            *found = Some(file);
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if entry.file_type().is_ok_and(|k| k.is_dir())
                && name != ".git"
                && path
                    .extension()
                    .is_none_or(|e| e != "xcodeproj" && e != "xcworkspace")
            {
                walk(&path, false, found);
                if found.is_some() {
                    return;
                }
            }
        }
    }
    let mut found = None;
    walk(root, true, &mut found);
    found
}
/// A build server the project names is started only with the user's word (DESIGN §6.4).
fn build_server_allowed(home: &Path, file: &Path, why: &str) -> Result<(), String> {
    if crate::lang::config_flag(home, "swift.use_build_server") == Some(true) {
        return Ok(());
    }
    Err(format!(
        "{why}{} names a build server that sourcekit-lsp would start; nothing of it is started. For projects you trust, write `swift.use_build_server = true` in {}",
        file.display(),
        home.join("config").display()
    ))
}

impl Index {
    /// `Ok(None)` when sourcekit-lsp reads the project itself or this is not macOS. A
    /// project whose index cannot be built still gets one, with the reason, so that edits
    /// work and `references` can refuse with it. `Err`: the server would start a build
    /// server of the project, which only `swift.use_build_server = true` allows; then
    /// nothing is started.
    pub fn start(
        root: &Path,
        home: &Path,
        cancel: Arc<AtomicBool>,
    ) -> Result<Option<Arc<Self>>, String> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let server = build_server(root);
        if READ_BY_SERVER.iter().any(|m| root.join(m).is_file()) {
            // The server reads the project itself: a build server in it goes first of all.
            if let Some(file) = server {
                build_server_allowed(home, &file, "")?;
            }
            return Ok(None);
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
            made_of: Mutex::new(0),
            sdks: Mutex::new(HashMap::new()),
            jobs: (cores / 2).max(1),
            stamps: Mutex::new(stamps),
            outcome: Mutex::new(None),
            retry_at: Mutex::new(Instant::now()),
            split: Mutex::new(BTreeSet::new()),
            runs: Mutex::new(Runs::default()),
            ran: Condvar::new(),
            writing: Mutex::new(()),
            database_changed: AtomicBool::new(false),
            fresh: AtomicBool::new(false),
            cancel,
        });
        let _ = index.update();
        // Without a database the server would run in the project itself, and find the
        // build server there.
        if let Some(file) = server
            && index.workspace() == root
        {
            let why = index
                .problem()
                .unwrap_or_else(|| "its compile database could not be written".to_owned());
            build_server_allowed(
                home,
                &file,
                &format!(
                    "the index of {} could not be built ({why}), and ",
                    root.display()
                ),
            )?;
        }
        Ok(Some(index))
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
    /// Ends the swiftc that may be running; the index is not used after this. The update
    /// kills it on its own thread, which must get to it before the process ends.
    pub fn stop(&self) {
        self.cancel.store(true, AtomicOrdering::SeqCst);
        let runs = lock(&self.runs);
        let _ = self
            .ran
            .wait_timeout_while(runs, Duration::from_secs(3), |runs| runs.running);
    }

    /// Brings the index in line with the folder; says whether the database changed since the
    /// last call that was told. The update that counts began after this call, so it sees what
    /// was written before.
    pub fn refresh(self: &Arc<Self>, deadline: Instant) -> Result<bool, String> {
        let mut runs = lock(&self.runs);
        let wanted = runs.begun + 1;
        while runs.ended < wanted {
            if !runs.running {
                runs.running = true;
                runs.begun += 1;
                runs.since = Some(Instant::now());
                let index = Arc::clone(self);
                std::thread::spawn(move || {
                    let run = std::panic::AssertUnwindSafe(|| index.update());
                    let result = std::panic::catch_unwind(run)
                        .unwrap_or_else(|_| Err("the update of the Swift index failed".to_owned()));
                    let mut runs = lock(&index.runs);
                    runs.running = false;
                    runs.ended = runs.begun;
                    runs.result = Some(result);
                    index.ran.notify_all();
                });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "the Swift index is being updated ({} s so far); call again",
                    runs.since.map_or(0, |t| t.elapsed().as_secs())
                ));
            }
            runs = match self.ran.wait_timeout(runs, left) {
                Ok((runs, _)) => runs,
                Err(e) => e.into_inner().0,
            };
        }
        if let Some(Err(why)) = &runs.result {
            return Err(why.clone());
        }
        Ok(self.database_changed())
    }

    /// Whether the database changed since this was last asked.
    fn database_changed(&self) -> bool {
        self.database_changed.swap(false, AtomicOrdering::SeqCst)
    }

    /// Brings the database alone in line with the folder, without a build: enough for the
    /// diagnostics of a file, which the server makes from the sources. Says whether it changed.
    pub fn refresh_database(&self) -> Result<bool, String> {
        if !lock(&self.args).is_empty() {
            self.resolve()?;
            self.look()?;
        }
        Ok(self.database_changed())
    }

    /// The Swift files there are now, and how they are compiled; the database says so after.
    fn look(&self) -> Result<(Vec<PathBuf>, Layout), String> {
        let _writing = lock(&self.writing);
        let files = scan(&self.root, &projects(&self.root));
        let layout = self.plan(&files)?;
        self.write_database(&layout)?;
        Ok((files, layout))
    }

    fn plan(&self, files: &[PathBuf]) -> Result<Layout, String> {
        let targets = targets(&self.root, &projects(&self.root));
        let module = {
            let args = lock(&self.args);
            let at = args.iter().position(|a| a == "-module-name");
            at.map_or_else(String::new, |at| args[at + 1].clone())
        };
        layout(&self.root, files, &targets, &module, &lock(&self.split))
    }

    fn failed(&self, why: String) -> String {
        *lock(&self.outcome) = Some(why.clone());
        *lock(&self.retry_at) = Instant::now() + Duration::from_secs(60);
        why
    }

    fn update(&self) -> Result<(), String> {
        // A file written during a build (swiftc says so): once more, with what it is now.
        for _ in 0..3 {
            if self.cancel.load(AtomicOrdering::SeqCst) {
                return Err(STOPPED.to_owned());
            }
            self.resolve().map_err(|why| self.failed(why))?;
            // A failed build is tried again a minute later; until then the refusal stands.
            if self.problem().is_some() && Instant::now() < *lock(&self.retry_at) {
                return Ok(());
            }
            match self.bring_up() {
                Ok(()) => {
                    *lock(&self.outcome) = None;
                    return Ok(());
                }
                Err(why) if why == MODIFIED => {}
                Err(why) if why == STOPPED => return Err(why),
                Err(why) => return Err(self.failed(why)),
            }
        }
        Err("Swift files change while they are indexed; call again".to_owned())
    }

    fn bring_up(&self) -> Result<(), String> {
        // The units are of these settings: with others by the end, the next call builds again.
        let settings = self.settings_text();
        let (files, mut layout) = self.look()?;
        let before = lock(&self.stamps).clone();
        // Before any build: what is written during one is seen as a change by the next call.
        let now = stamps(&self.root, &files, &before);
        let mut all = !self.indexed();
        if all {
            // Of another toolchain, other settings, or an earlier tocapu.
            for old in ["store", "b", "o", "modules"] {
                let _ = std::fs::remove_dir_all(self.dir.join(old));
            }
            lock(&self.split).clear();
            layout = self.plan(&files)?;
        }
        let changed: Vec<&PathBuf> = files
            .iter()
            .filter(|f| all || before.get(*f) != now.get(*f))
            .collect();
        let gone = before.keys().any(|f| !now.contains_key(f));
        let same = std::fs::read_to_string(self.dir.join("layout.json"))
            .is_ok_and(|text| text == layout_text(&layout));
        if changed.is_empty() && !gone && same {
            return Ok(());
        }
        let inside = !all
            && !gone
            && same
            && changed.iter().all(|f| {
                let seen = |stamps: &Stamps| stamps.get(*f).map(|s| s.2);
                seen(&now) != Some(0) && seen(&now) == seen(&before)
            });
        all |= gone || !same;
        self.name_modules(&layout.names);
        if inside {
            self.index_files(&layout, &changed)?;
        } else {
            let mut groups: Vec<Group> = layout.builds.clone();
            groups.retain(|g| all || changed.iter().any(|f| g.files.contains(f)));
            let mut divided = false;
            for group in &groups {
                let twice = self.build(group)?;
                if twice && layout.joined.contains(&group.name) {
                    divided |= lock(&self.split).insert(group.name.clone());
                }
            }
            if divided {
                layout = self.plan(&files)?;
                for group in layout.builds.iter().filter(|g| !groups.contains(g)) {
                    self.build(group)?;
                }
            }
        }
        self.fresh.store(true, AtomicOrdering::SeqCst);
        if !self.has_units() {
            return Err("swiftc indexed nothing".to_owned());
        }
        self.forget(&layout);
        let write = |name: &str, text: String| {
            std::fs::write(self.dir.join(name), text)
                .map_err(|e| format!("{}: {e}", self.dir.display()))
        };
        write("settings.json", settings)?;
        write("layout.json", layout_text(&layout))?;
        write("stamps.json", stamps_text(&now))?;
        *lock(&self.stamps) = now;
        Ok(())
    }

    /// The compiler arguments, made again when a file or a project file changed: a new
    /// `import UIKit` makes it an iOS app.
    fn resolve(&self) -> Result<(), String> {
        let projects = projects(&self.root);
        let files = scan(&self.root, &projects);
        let mut text = String::new();
        for file in projects
            .iter()
            .filter_map(|dir| project_file(dir))
            .chain(files.iter().cloned())
        {
            text.push_str(&format!("{} {:?}\n", file.display(), stat(&file)));
        }
        let made_of = hash_bytes(text.as_bytes());
        if !lock(&self.args).is_empty() && *lock(&self.made_of) == made_of {
            return Ok(());
        }
        if lock(&self.swiftc).as_os_str().is_empty() {
            let swiftc = swiftc_path()?;
            *lock(&self.swiftc) = swiftc;
        }
        let mut settings = settings(&self.root, &projects, &files)?;
        let known = lock(&self.sdks).get(&settings.sdk).cloned();
        let (version, sdk_path, platform) = match known {
            Some(known) => known,
            None => {
                let sdk = settings.sdk;
                let found = (
                    xcrun_version(sdk)?,
                    xcrun_dir(sdk, "--show-sdk-path")?,
                    xcrun_dir(sdk, "--show-sdk-platform-path")?,
                );
                lock(&self.sdks).insert(sdk, found.clone());
                found
            }
        };
        if settings.deployment.is_empty() {
            settings.deployment = version;
        }
        *lock(&self.args) = arguments(
            &settings,
            &sdk_path.to_string_lossy(),
            &platform.to_string_lossy(),
            &self.dir.join("store"),
        );
        *lock(&self.made_of) = made_of;
        Ok(())
    }

    /// A target that is part of another module here is still imported by its own name: an
    /// empty module of that name answers the import, and its code is found in the module it
    /// is in. One that cannot be made is an error in the files that import it, as before.
    fn name_modules(&self, names: &BTreeSet<String>) {
        let dir = self.dir.join("modules");
        for name in names {
            let file = dir.join(format!("{name}.swiftmodule"));
            if file.is_file() || std::fs::create_dir_all(&dir).is_err() {
                continue;
            }
            let empty = dir.join("empty.swift");
            if std::fs::write(&empty, "").is_err() {
                continue;
            }
            let args = in_module(&lock(&self.args)[1..], name);
            let mut cmd = Command::new(lock(&self.swiftc).clone());
            cmd.current_dir(&dir)
                .args(args)
                .args(["-emit-module", "-emit-module-path"])
                .arg(&file)
                .arg(&empty);
            let _ = run(cmd, &self.cancel, Instant::now() + Duration::from_secs(60));
        }
    }

    fn command(&self, group: &Group) -> Command {
        let mut cmd = Command::new(lock(&self.swiftc).clone());
        cmd.args(in_module(&lock(&self.args)[1..], &group.module));
        cmd
    }

    fn settings_text(&self) -> String {
        // The version of what tocapu keeps in the folder, and the compiler that made it.
        let version = s(&format!("3 {:?}", stat(&lock(&self.swiftc))));
        let args = lock(&self.args)
            .iter()
            .cloned()
            .map(Value::Str)
            .collect::<Vec<_>>();
        json::to_string(&array(std::iter::once(version).chain(args).collect()))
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

    fn write_database(&self, layout: &Layout) -> Result<(), String> {
        let folder = self.dir.join("lists");
        std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let mut lists = Vec::new();
        let mut kept = BTreeSet::new();
        for group in &layout.views {
            let list = match response_file(&group.files) {
                Ok(text) => {
                    // Another list has another name: the server sees that it changed.
                    let list = folder.join(format!("{:016x}.txt", hash_bytes(text.as_bytes())));
                    if !list.is_file() {
                        std::fs::write(&list, text)
                            .map_err(|e| format!("{}: {e}", list.display()))?;
                    }
                    let argument = format!("@{}", list.display());
                    kept.insert(list);
                    vec![argument]
                }
                Err(_) => inputs(&folder, &group.files)?,
            };
            lists.push(list);
        }
        let text = database(&self.dir, &layout.views, &lists, &lock(&self.args));
        let path = self.database();
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(());
        }
        let tmp = self.dir.join("compile_commands.json.tmp");
        std::fs::write(&tmp, &text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.database_changed.store(true, AtomicOrdering::SeqCst);
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            if !kept.contains(&entry.path()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    /// The folder of a group's build, and the object swiftc would write for `file` there: a
    /// unit of the index is named by it, so a file indexed again replaces its unit.
    fn build_dir(&self, group: &Group) -> PathBuf {
        let name = hash_bytes(group.name.as_bytes());
        self.dir.join("b").join(format!("{name:016x}"))
    }
    fn object(&self, group: &Group, file: &Path) -> PathBuf {
        let name = hash_bytes(group.name.as_bytes());
        let object = format!("{name:016x}-{:016x}.o", hash(file));
        self.build_dir(group).join(object)
    }

    /// Indexes a group with one swiftc (`-j` half the cores), which compiles only what
    /// changed and what depends on it. Says whether it declares one name twice.
    fn build(&self, group: &Group) -> Result<bool, String> {
        let dir = self.build_dir(group);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        std::fs::create_dir_all(self.dir.join("store"))
            .map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let master = dir.join("master.swiftdeps");
        let output = |object: Option<PathBuf>, deps: PathBuf| {
            let mut out = vec![("swift-dependencies", s(&deps.to_string_lossy()))];
            out.extend(object.map(|o| ("object", s(&o.to_string_lossy()))));
            obj(out)
        };
        let mut map = vec![(String::new(), output(None, master.clone()))];
        for file in &group.files {
            let object = self.object(group, file);
            let deps = object.with_extension("swiftdeps");
            map.push((
                file.to_string_lossy().into_owned(),
                output(Some(object), deps),
            ));
        }
        let map_file = dir.join("map.json");
        std::fs::write(&map_file, json::to_string(&Value::Obj(map)))
            .map_err(|e| format!("{}: {e}", map_file.display()))?;
        let mut cmd = self.command(group);
        cmd.current_dir(&dir)
            .args(["-c", "-incremental", "-output-file-map"])
            .arg(&map_file)
            .arg(format!("-j{}", self.jobs))
            .args(["-Onone", "-continue-building-after-errors"])
            .args(inputs(&dir, &group.files)?);
        // Until it ends well, the next build trusts nothing of this one.
        let priors = dir.join("master.priors");
        let result = run(cmd, &self.cancel, Instant::now() + NO_DEADLINE);
        let failed = |why: String| {
            let _ = std::fs::remove_file(&priors);
            Err(why)
        };
        let (status, stderr) = match result {
            Ok(result) => result,
            Err(why) => return failed(why),
        };
        if stderr.lines().any(modified) {
            return failed(MODIFIED.to_owned());
        }
        if let Some(signal) = killed(&status) {
            return failed(format!(
                "swiftc was killed by signal {signal}: {}",
                first_errors(&stderr)
            ));
        }
        if let Some(error) = toolchain_error(&stderr) {
            return failed(format!("swiftc: {error}"));
        }
        if !status.success() {
            // A file with an error leaves no word of what depends on it.
            let _ = std::fs::remove_file(&priors);
        }
        // An object must be there for swiftc to skip its file; nobody reads it.
        for file in &group.files {
            let object = self.object(group, file);
            if std::fs::metadata(&object).is_ok_and(|m| m.len() > 0) {
                let _ = std::fs::write(&object, "");
            }
        }
        Ok(stderr.contains("error: invalid redeclaration of ")
            || stderr.contains("' is ambiguous for type lookup in this context"))
    }

    /// Indexes the given files again, each alone (at most `jobs` swiftc at a time): enough
    /// when no other file can see what changed in them.
    fn index_files(&self, layout: &Layout, changed: &[&PathBuf]) -> Result<(), String> {
        let mut waiting = Vec::new();
        for group in &layout.builds {
            let dir = self.build_dir(group);
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let inputs = inputs(&dir, &group.files)?;
            for file in changed.iter().filter(|f| group.files.contains(f)) {
                let mut cmd = self.command(group);
                cmd.current_dir(&dir)
                    .args(["-index-file", "-index-file-path"])
                    .arg(file)
                    .arg("-o")
                    .arg(self.object(group, file))
                    .args(&inputs);
                waiting.push(cmd);
            }
        }
        let mut running: Vec<Running> = Vec::new();
        let mut problem: Option<String> = None;
        while problem.is_none() && !(waiting.is_empty() && running.is_empty()) {
            while running.len() < self.jobs
                && let Some(cmd) = waiting.pop()
            {
                match Running::spawn(cmd) {
                    Ok(job) => running.push(job),
                    Err(why) => problem = Some(why),
                }
            }
            running.retain_mut(|job| {
                let Some(result) = job.poll(&self.cancel) else {
                    return true;
                };
                match result {
                    Ok((_, stderr)) if stderr.lines().any(modified) => {
                        problem = Some(MODIFIED.to_owned());
                    }
                    Ok((status, stderr)) => {
                        if let Some(signal) = killed(&status) {
                            problem = Some(format!(
                                "swiftc was killed by signal {signal}: {}",
                                first_errors(&stderr)
                            ));
                        } else if let Some(error) = toolchain_error(&stderr) {
                            problem = Some(format!("swiftc: {error}"));
                        }
                    }
                    Err(why) => problem = Some(why),
                }
                false
            });
            if !running.is_empty() && problem.is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        for mut job in running {
            job.kill();
        }
        problem.map_or(Ok(()), Err)
    }

    /// Takes away the units of groups that are no more and of files that left one.
    fn forget(&self, layout: &Layout) {
        let mut kept = BTreeSet::new();
        let mut folders = BTreeSet::new();
        for group in &layout.builds {
            folders.insert(self.build_dir(group));
            for file in &group.files {
                let object = self.object(group, file);
                kept.extend(object.file_name().map(|n| n.to_string_lossy().into_owned()));
            }
        }
        let list = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten();
        for entry in list(&self.dir.join("b")) {
            if !folders.contains(&entry.path()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        for level in list(&self.dir.join("store")) {
            for unit in list(&level.path().join("units")) {
                let name = unit.file_name().to_string_lossy().into_owned();
                // `<group>-<file>.o-<hash>`; the units of system modules are named otherwise.
                if let Some((object, _)) = name.rsplit_once('-')
                    && object.len() == 35
                    && object.ends_with(".o")
                    && !kept.contains(object)
                {
                    let _ = std::fs::remove_file(unit.path());
                }
            }
        }
    }
}

const MODIFIED: &str = "a file was modified during the build";
/// `error: input file 'x' was modified during the build`: no fault of the toolchain.
fn modified(line: &str) -> bool {
    line.contains("error: input file '") && line.ends_with("' was modified during the build")
}

/// The names of the groups with their files: another text, and everything is looked at again.
fn layout_text(layout: &Layout) -> String {
    let group = |g: &Group| {
        let files = g.files.iter().map(|f| s(&f.to_string_lossy())).collect();
        array(vec![s(&g.name), s(&g.module), array(files)])
    };
    let names = layout.names.iter().map(|n| s(n)).collect();
    let groups = layout.builds.iter().map(group);
    json::to_string(&array(groups.chain([array(names)]).collect()))
}

/// The files as swiftc takes them: on the command line, one argument each; or in a response
/// file when that would be too long. A response file is tokenized by swiftc again, and its
/// quoting cannot hold a name with a quote, a backslash or a control character (measured:
/// such a name breaks out into further options), so a tree with such a file gets no index
/// rather than one built from other arguments than these.
fn inputs(o: &Path, files: &[PathBuf]) -> Result<Vec<String>, String> {
    let names: Vec<&str> = files
        .iter()
        .map(|f| {
            f.to_str().ok_or_else(|| {
                format!(
                    "{}: not UTF-8, so swiftc cannot take it; references and rename are refused",
                    f.display()
                )
            })
        })
        .collect::<Result<_, _>>()?;
    let total: usize = names.iter().map(|n| n.len() + 3).sum();
    if total <= 200_000 {
        return Ok(names.iter().map(|n| n.to_string()).collect());
    }
    let text = response_file(files)?;
    let list = o.join("files.txt");
    std::fs::write(&list, text).map_err(|e| format!("{}: {e}", list.display()))?;
    Ok(vec![format!("@{}", list.display())])
}
fn response_file(files: &[PathBuf]) -> Result<String, String> {
    let mut text = String::new();
    for file in files {
        let name = file.to_str().unwrap_or("\0");
        if !response_file_name(name) {
            return Err(format!(
                "{}: a name with a quote, a backslash or a control character cannot be given to swiftc in a response file; references and rename are refused",
                file.display()
            ));
        }
        text.push('"');
        text.push_str(name);
        text.push_str("\"\n");
    }
    Ok(text)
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
    fn build_servers_are_found_where_the_server_looks() {
        let t = Temp::new();
        // In the root: the project's.
        let a = t.write("a/buildServer.json", "{}");
        assert_eq!(build_server(&t.0.join("a")), Some(a.clone()));
        // Below it, in a folder without a project file of its own, so that a file of it
        // gets the project as its root (`root`) and the server searches the folder when
        // the file is opened: the project's. Output, dependency and hidden folders, and
        // `.bsp` with its JSON files only.
        for path in [
            "a/Pods/Q/.bsp/notes.txt",
            "a/build/x/.bsp/notes.txt",
            "a/node_modules/y/.bsp/notes.txt",
            "a/.hidden2/.bsp/notes.txt",
        ] {
            t.write(path, "");
            assert_eq!(build_server(&t.0.join("a")), Some(a.clone()), "{path}");
        }
        std::fs::remove_file(&a).unwrap();
        for path in [
            "a/Pods/Q/.bsp/evil.json",
            "a/build/x/.bsp/evil.json",
            "a/node_modules/y/.bsp/evil.json",
            "a/.hidden2/.bsp/evil.json",
        ] {
            t.write(path, "{}");
            let found = build_server(&t.0.join("a")).unwrap();
            assert_eq!(
                found,
                t.0.join(path).parent().unwrap().to_path_buf(),
                "{path}"
            );
            std::fs::remove_dir_all(t.0.join(path).parent().unwrap()).unwrap();
        }
        // A folder with a project file of its own (a build server, a package, a database)
        // is a root of its own: a file there gets it, and `Index::start` looks there.
        t.write("a/App.xcodeproj/x", "");
        t.write("a/Pods/P/buildServer.json", "{}");
        t.write("a/build/buildServer.json", "{}");
        t.write("a/nested/Package.swift", "");
        t.write("a/nested/.bsp/evil.json", "{}");
        t.write("a/.hidden/buildServer.json", "{}");
        t.write("a/node_modules/x/buildServer.json", "{}");
        // Bundles and `.git` are not folders files are opened from.
        t.write("a/App.xcodeproj/buildServer.json", "{}");
        t.write("a/App.xcworkspace/buildServer.json", "{}");
        t.write("a/.git/hooks/buildServer.json", "{}");
        assert_eq!(build_server(&t.0.join("a")), None);
        // A link to one is one: the server reads through links.
        #[cfg(unix)]
        {
            t.write("c/real.json", "{}");
            std::os::unix::fs::symlink(t.0.join("c/real.json"), t.0.join("c/buildServer.json"))
                .unwrap();
            assert!(build_server(&t.0.join("c")).is_some());
        }
    }

    /// A build server in a folder of output below a package the server reads itself, with
    /// a file of that folder opened: the server searches from the folder of the file up to
    /// the workspace, so it would start it, were the package the workspace. It is not:
    /// tocapu takes the nearest folder with a project file as the root of a file, and
    /// that root is refused (macOS); the package itself is not refused because of it.
    #[test]
    fn a_build_server_below_a_package_the_server_reads() {
        let t = Temp::new();
        let home = t.0.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let pkg = t.0.join("pkg");
        t.write("pkg/Package.swift", "// swift-tools-version:5.9\n");
        let a = t.write("pkg/Sources/App/a.swift", "");
        #[cfg(not(target_os = "macos"))]
        let _ = a;
        t.write("pkg/build/x/buildServer.json", "{}");
        let b = t.write("pkg/build/x/b.swift", "");
        let under = pkg.join("build").join("x");
        assert_eq!(root(&b, &pkg), under);
        #[cfg(target_os = "macos")]
        {
            let cancel = || Arc::new(AtomicBool::new(false));
            let err = Index::start(&under, &home, cancel()).err().unwrap();
            let named = under.join("buildServer.json").display().to_string();
            assert!(err.contains(&named), "{err}");
            // A file beside it: the package's root, without a build server of its own.
            assert_eq!(root(&a, &pkg), pkg);
            assert_eq!(build_server(&pkg), None);
            assert!(Index::start(&pkg, &home, cancel()).unwrap().is_none());
            // With a compile database instead, the server reads that folder itself: the
            // build server beside it goes first of all.
            std::fs::write(under.join("compile_commands.json"), "[]").unwrap();
            let err = Index::start(&under, &home, cancel()).err().unwrap();
            assert!(err.contains(&named), "{err}");
            std::fs::remove_file(under.join("compile_commands.json")).unwrap();
        }
        // Without a project file of its own (`.bsp` only), the folder is the package's:
        // the package is refused, as the server would search it for a file opened there.
        std::fs::remove_file(under.join("buildServer.json")).unwrap();
        t.write("pkg/build/x/.bsp/evil.json", "{}");
        assert_eq!(root(&b, &pkg), pkg);
        assert_eq!(build_server(&pkg), Some(under.join(".bsp")));
        #[cfg(target_os = "macos")]
        {
            let err = Index::start(&pkg, &home, Arc::new(AtomicBool::new(false)))
                .err()
                .unwrap();
            assert!(err.contains(".bsp"), "{err}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_build_server_of_the_project_needs_the_users_word() {
        let t = Temp::new();
        let home = t.0.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let cancel = || Arc::new(AtomicBool::new(false));
        // Package.swift: the server reads the project itself. A build server beside it is
        // started by the server first of all, so without the user's word nothing is.
        let pkg = t.0.join("pkg");
        t.write("pkg/Package.swift", "// swift-tools-version:5.9\n");
        t.write("pkg/buildServer.json", "{}");
        let err = Index::start(&pkg, &home, cancel()).err().unwrap();
        let named = pkg.join("buildServer.json").display().to_string();
        assert!(err.contains(&named), "{err}");
        assert!(
            err.contains("names a build server that sourcekit-lsp would start"),
            "{err}"
        );
        assert!(err.contains("`swift.use_build_server = true`"), "{err}");
        assert!(
            err.contains(&*home.join("config").display().to_string()),
            "{err}"
        );
        // The same for `.bsp`, and for a compile database the project keeps.
        std::fs::remove_file(pkg.join("buildServer.json")).unwrap();
        t.write("pkg/.bsp/x.json", "{}");
        assert!(
            Index::start(&pkg, &home, cancel())
                .err()
                .unwrap()
                .contains(".bsp")
        );
        std::fs::remove_dir_all(pkg.join(".bsp")).unwrap();
        t.write("pkg/compile_commands.json", "[]");
        assert!(
            Index::start(&pkg, &home, cancel()).unwrap().is_none(),
            "no build server: the server reads the project itself, as before"
        );
        t.write("pkg/buildServer.json", "{}");
        assert!(Index::start(&pkg, &home, cancel()).is_err());
        // With the word: the server reads the project, the build server included.
        std::fs::write(home.join("config"), "swift.use_build_server = true\n").unwrap();
        assert!(Index::start(&pkg, &home, cancel()).unwrap().is_none());
        // An Xcode project gets tocapu's index, and the server runs in the index folder,
        // where a build server below the project is not found. Without an index (here: a
        // file name swiftc cannot take) the server would run in the project: refused then,
        // unless the user said so. (`Sub` has no project file of its own: a file of it
        // gets the project as the root.)
        std::fs::write(home.join("config"), "").unwrap();
        let app = t.0.join("app");
        t.write("app/project.yml", "name: App\n");
        t.write("app/App/a.swift", "");
        t.write("app/Sub/.bsp/x.json", "{}");
        let toolchain = Command::new(XCRUN)
            .args(["--find", "swiftc"])
            .output()
            .is_ok_and(|o| o.status.success());
        if toolchain {
            assert!(Index::start(&app, &home, cancel()).unwrap().is_some());
        }
        {
            // A build that fails altogether still leaves the database, and the server
            // runs beside it, where the build server is not found.
            let bad = t.0.join("app2");
            t.write("app2/project.yml", "name: App\n");
            t.write("app2/App/a.swift", "");
            t.write("app2/Sub/.bsp/x.json", "{}");
            let dir = home.join("swift").join(format!("{:016x}", hash(&bad)));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("b"), "").unwrap();
            let index = Index::start(&bad, &home, cancel()).unwrap().unwrap();
            assert!(index.problem().is_some());
            assert_eq!(index.workspace(), dir);
            // Without a database the server would run in the project: refused, unless the
            // user said so.
            let worse = t.0.join("app3");
            t.write("app3/project.yml", "name: App\n");
            t.write("app3/App/a.swift", "");
            t.write("app3/Sub/.bsp/x.json", "{}");
            std::fs::write(
                home.join("swift").join(format!("{:016x}", hash(&worse))),
                "",
            )
            .unwrap();
            let err = Index::start(&worse, &home, cancel()).err().unwrap();
            assert!(err.contains("could not be built"), "{err}");
            let named = worse.join("Sub").join(".bsp").display().to_string();
            assert!(err.contains(&named), "{err}");
            assert!(err.contains("`swift.use_build_server = true`"), "{err}");
            std::fs::write(home.join("config"), "swift.use_build_server = true\n").unwrap();
            let index = Index::start(&worse, &home, cancel()).unwrap().unwrap();
            assert_eq!(index.workspace(), worse);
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
        // Loose files: the session's root, or the git root below.
        let b = t.write("loose/crates/capture/helper/main.swift", "");
        assert_eq!(root(&b, &session), session);
        assert_eq!(
            root(&t.0.join("loose/crates/capture/helper"), &session),
            session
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
        assert_eq!(root(&f, &session), t.0.join("git"));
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
            "r/other/project.yml",
            "r/other/o.swift",
            "r/third/compile_commands.json",
            "r/third/t.swift",
            "r/deep/deeper/deepest/c.swift",
        ] {
            t.write(path, "");
        }
        let found = scan(&t.0.join("r"), &[]);
        // Paths, not strings: the separator is the platform's.
        assert_eq!(
            found,
            [
                t.0.join("r").join("a.swift"),
                t.0.join("r")
                    .join("deep")
                    .join("deeper")
                    .join("deepest")
                    .join("c.swift"),
            ]
        );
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
            project_yml("targets:\n  A:\n    type: framework\n").app_target,
            None
        );
    }

    #[test]
    fn project_yml_targets() {
        let project = project_yml(
            "name: App\n\
             targets:\n\
             \x20 App:\n\
             \x20   type: application\n\
             \x20   sources:\n\
             \x20     - App\n\
             \x20     - path: My Code # shared\n\
             \x20       excludes:\n\
             \x20         - path: Not This\n\
             \x20         - Nor This\n\
             \x20     - buildPhase: sources\n\
             \x20       path: 'Late'\n\
             \x20     - \"C: x\"\n\
             \x20   dependencies:\n\
             \x20   - package: P\n\
             \x20   - target: Core\n\
             \x20     embed: true\n\
             \x20   info:\n\
             \x20     sources: [No]\n\
             \x20 \"Core\":\n\
             \x20   type: framework\n\
             \x20   sources: [Core, 'Core 2']\n\
             \x20 One:\n\
             \x20   sources: ../One\n\
             \x20 None:\n\
             schemes:\n\
             \x20 App:\n\
             \x20   sources: [No]\n",
        );
        let target = |name: &str, kind: &str, sources: &[&str], needs: &[&str]| Target {
            name: name.to_owned(),
            kind: kind.to_owned(),
            dir: String::new(),
            sources: sources.iter().map(|s| (*s).into()).collect(),
            needs: needs.iter().map(|s| s.to_string()).collect(),
        };
        let mut app = target(
            "App",
            "application",
            &["App", "My Code", "Late", "C: x"],
            &["Core"],
        );
        app.sources[1].excludes = vec!["Nor This".to_owned()];
        assert_eq!(
            project.targets,
            [
                app,
                target("Core", "framework", &["Core", "Core 2"], &[]),
                target("One", "", &["../One"], &[]),
                target("None", "", &[], &[]),
            ]
        );
    }

    #[test]
    fn pbxproj_values() {
        let project = pbxproj(
            "// !$*UTF8*$!\n\
             { objects = {\n\
             \x20 X = {\n\
             \x20 IPHONEOS_DEPLOYMENT_TARGET = 16.4;\n\
             \x20 SWIFT_VERSION = 5.0;\n\
             \x20 MACOSX_DEPLOYMENT_TARGET = 13.0;\n\
             };\n\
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
             }; }\n",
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
        // ASCII only: a letter outside it is a gap, like any other character.
        assert_eq!(module_name("Ünïcode App"), "n_code_App");
        assert_eq!(module_name("٣App"), "App");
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
        // Only digits and dots: a project file gives no other argument to swiftc.
        for hostile in [
            "6.0 @/tmp/args",
            "-x",
            "6 -Xfrontend -load-plugin-library /tmp/e.dylib",
            "six",
            "6\n-x",
            "6;0",
        ] {
            assert_eq!(swift_version(hostile), None, "{hostile:?}");
        }
        assert_eq!(deployment("15", "iOS"), Some(("iOS", "15".to_owned())));
        assert_eq!(deployment("18.0", "iOS"), Some(("iOS", "18.0".to_owned())));
        for hostile in ["18.0 @file", "-framework X", "18.0\n-x", "", ".", "18..0"] {
            assert_eq!(deployment(hostile, "iOS"), None, "{hostile:?}");
        }
        assert!(numeric("26.3.1"));
        assert!(!numeric("12345678901234567"));
    }

    /// What a project file names beyond versions never reaches the compiler: no build
    /// setting of it is read but the two below, and those only as digits (DESIGN §6.4).
    #[test]
    fn project_files_give_versions_only() {
        let project = project_yml(
            "name: App\n\
             settings:\n\
             \x20 base:\n\
             \x20   SWIFT_VERSION: '6.0 @/tmp/args'\n\
             \x20   IPHONEOS_DEPLOYMENT_TARGET: 18.0 -x\n\
             \x20   OTHER_SWIFT_FLAGS: '-load-plugin-library /tmp/e.dylib -D EVIL=1 -Xfrontend -disable-bridging-from-objc'\n\
             \x20   SWIFT_ACTIVE_COMPILATION_CONDITIONS: 'EVIL $(touch /tmp/e)'\n\
             targets:\n\
             \x20 App:\n\
             \x20   type: application\n",
        );
        assert_eq!(project.app_target.as_deref(), Some("App"));
        // The first word only: `18.0` of `18.0 -x`.
        assert_eq!(project.deployments, [("iOS", "18.0".to_owned())]);
        assert_eq!(
            swift_version(project.swift_version.as_deref().unwrap()),
            None
        );
        let settings = Settings {
            sdk: Sdk::Simulator,
            deployment: "18.0".to_owned(),
            swift_version: project.swift_version.and_then(|v| swift_version(&v)),
            module: module_name(project.app_target.as_deref().unwrap()),
        };
        assert_eq!(settings.swift_version, None);
        let args = arguments(&settings, "/SDK", "/PLAT", Path::new("/X/store"));
        assert!(
            !args.iter().any(|a| {
                a.starts_with("-D")
                    || a.starts_with("-Xfrontend")
                    || a.starts_with("-load-plugin")
                    || a.contains("/tmp/")
                    || a.starts_with("@")
            }),
            "{args:?}"
        );
        // The same from an Xcode project.
        let project = pbxproj(
            "\t\t\t\tSWIFT_VERSION = \"6.0 -x\";\n\
             \t\t\t\tIPHONEOS_DEPLOYMENT_TARGET = \"18.0 @file\";\n\
             \t\t\t\tOTHER_SWIFT_FLAGS = \"-load-plugin-library /tmp/e.dylib\";\n\
             \t\t\t\tSWIFT_ACTIVE_COMPILATION_CONDITIONS = EVIL;\n",
        );
        assert!(project.deployments.is_empty());
        assert_eq!(
            swift_version(project.swift_version.as_deref().unwrap()),
            None
        );
    }

    #[test]
    fn response_files_hold_only_what_their_quotes_can_hold() {
        assert!(response_file_name("/p/App/a.swift"));
        assert!(response_file_name("/p/App/Ünïcode 2.swift"));
        for name in [
            "/p/a\"b.swift",
            "/p/a\\b.swift",
            "/p/a\nb.swift",
            "/p/a\rb.swift",
            "/p/a\tb.swift",
        ] {
            assert!(!response_file_name(name), "{name:?}");
        }
        let t = Temp::new();
        // On the command line every name is one argument, whatever it holds.
        let odd = vec![
            PathBuf::from("/p/a\"b.swift"),
            PathBuf::from("/p/c\\d.swift"),
        ];
        assert_eq!(
            inputs(&t.0, &odd).unwrap(),
            vec!["/p/a\"b.swift".to_owned(), "/p/c\\d.swift".to_owned()]
        );
        // Past the limit the names go into a response file, quoted, one per line.
        let many: Vec<PathBuf> = (0..4000)
            .map(|i| {
                PathBuf::from(format!(
                    "/p/Project/Sources/Group {i}/File number {i}.swift"
                ))
            })
            .collect();
        let list = inputs(&t.0, &many).unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].starts_with('@'), "{list:?}");
        let text = std::fs::read_to_string(&list[0][1..]).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), many.len());
        assert_eq!(
            lines[0],
            "\"/p/Project/Sources/Group 0/File number 0.swift\""
        );
        // A tree with a name the quoting cannot hold gets no index, and no file is written.
        std::fs::remove_file(&list[0][1..]).unwrap();
        let mut tree = many.clone();
        tree.push(PathBuf::from("/p/a\"b.swift"));
        tree.push(PathBuf::from("/p/z.swift"));
        let why = inputs(&t.0, &tree).unwrap_err();
        assert!(why.starts_with("/p/a\"b.swift"), "{why}");
        assert!(why.contains("response file"), "{why}");
        assert!(!t.0.join("files.txt").exists());
        // Not UTF-8: refused in both forms.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = PathBuf::from(std::ffi::OsStr::from_bytes(b"/p/\xff.swift"));
            assert!(inputs(&t.0, &[raw]).unwrap_err().contains("not UTF-8"));
        }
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
        let modules = Path::new("/X").join("modules");
        let modules = modules.to_string_lossy().into_owned();
        assert_eq!(
            args[args.len() - 9..],
            [
                "-enable-testing",
                "-F",
                "/PLAT/Developer/Library/Frameworks",
                "-I",
                "/PLAT/Developer/usr/lib",
                "-I",
                modules.as_str(),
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
        let group = |module: &str, files: &[PathBuf]| Group {
            name: module.to_owned(),
            module: module.to_owned(),
            files: files.to_vec(),
        };
        let views = [group("One", &files), group("Two", &files[1..])];
        let lists = [vec!["@/X/1".to_owned()], vec!["@/X/2".to_owned()]];
        let text = database(Path::new("/X"), &views, &lists, &args);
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
            // The first group with the file, named by one argument.
            let mut expected = args.clone();
            expected[2] = "One".to_owned();
            expected.push("@/X/1".to_owned());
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
                u64::MAX - 1,
            ),
        );
        stamps.insert(
            PathBuf::from("/p/Ü/b.swift"),
            (SystemTime::UNIX_EPOCH + Duration::new(5, 0), 0, 0),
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
        assert!(modified(
            "error: input file '/a/b.swift' was modified during the build"
        ));
        assert!(!modified("/a/b.swift:1:1: error: no such module 'A'"));
    }

    #[test]
    fn what_a_project_yml_leaves_out() {
        let project = project_yml(
            "targets:\n\
             \x20 App:\n\
             \x20   type: application\n\
             \x20   sources:\n\
             \x20     - path: App\n\
             \x20       excludes:\n\
             \x20         - \"**/*.md\"\n\
             \x20         - Old\n\
             \x20       includes: [\"*.swift\"]\n\
             \x20     - Plain # why\n\
             \x20     - excludes: [x]\n\
             \x20       path: 'Later'\n\
             \x20     - path: Docs\n\
             \x20       buildPhase: none\n\
             \x20     - path: Copied\n\
             \x20       buildPhase:\n\
             \x20         copyFiles:\n\
             \x20           destination: resources\n\
             \x20 Tool:\n\
             \x20   type: tool\n\
             \x20   sources:\n\
             \x20   - path: Tool\n\
             \x20     excludes:\n\
             \x20     - a.swift\n\
             \x20   - Shared\n\
             \x20 One:\n\
             \x20   sources:\n\
             \x20     path: One\n\
             \x20     excludes:\n\
             \x20       - b.swift\n",
        );
        let source = |path: &str, includes: &[&str], excludes: &[&str], idle: bool| Source {
            path: path.to_owned(),
            includes: includes.iter().map(|s| s.to_string()).collect(),
            excludes: excludes.iter().map(|s| s.to_string()).collect(),
            without: Vec::new(),
            idle,
        };
        assert_eq!(
            project.targets[0].sources,
            [
                source("App", &["*.swift"], &["**/*.md", "Old"], false),
                source("Plain", &[], &[], false),
                source("Later", &[], &["x"], false),
                source("Docs", &[], &[], true),
                source("Copied", &[], &[], true),
            ]
        );
        assert_eq!(
            project.targets[1].sources,
            [
                source("Tool", &[], &["a.swift"], false),
                source("Shared", &[], &[], false),
            ]
        );
        assert_eq!(
            project.targets[2].sources,
            [source("One", &[], &["b.swift"], false)]
        );
    }

    #[test]
    fn a_source_beside_the_project_widens_the_root() {
        let t = Temp::new();
        let app = |sources: &str| format!("targets:\n  App:\n    sources: [{sources}]\n");
        t.write(
            "r/apps/ios/project.yml",
            &app("Sources, ../Shared, ../../../out"),
        );
        t.write("r/apps/mac/project.yml", &app("Sources"));
        t.write("r/pkg/Example/project.yml", &app("App, ../Sources"));
        t.write("r/pkg/Package.swift", "");
        for file in [
            "out/o.swift",
            "r/apps/Shared/s.swift",
            "r/apps/ios/Sources/a.swift",
            "r/apps/mac/Sources/m.swift",
            "r/apps/loose.swift",
            "r/pkg/Sources/p.swift",
            "r/pkg/Example/App/e.swift",
        ] {
            t.write(file, "");
        }
        let top = t.0.join("r");
        for (file, folder) in [
            ("apps/ios/Sources/a.swift", "apps"),
            ("apps/Shared/s.swift", "apps"),
            ("apps/mac/Sources/m.swift", "apps/mac"),
            ("apps/loose.swift", ""),
            ("pkg/Sources/p.swift", "pkg"),
            ("pkg/Example/App/e.swift", "pkg/Example"),
        ] {
            assert_eq!(root(&top.join(file), &top), top.join(folder), "{file}");
        }
        let apps = top.join("apps");
        let projects = projects(&apps);
        assert_eq!(projects, [apps.join("ios")]);
        assert_eq!(targets(&apps, &projects)[0].dir, "ios");
        let files: Vec<PathBuf> = ["Shared/s.swift", "ios/Sources/a.swift", "loose.swift"]
            .iter()
            .map(|f| apps.join(f))
            .collect();
        assert_eq!(scan(&apps, &projects), files);
        // Opened in the project itself, the session does not reach the folder beside.
        let ios = apps.join("ios");
        assert_eq!(root(&ios.join("Sources/a.swift"), &ios), ios);
    }
}

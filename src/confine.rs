//! What a project may make sourcekit-lsp and clangd run (DESIGN §6.4). Both take compiler flags from
//! files of the project, and a flag can name a library to load or a program to start.
//!
//! clangd starts programs and loads libraries itself, so it can be kept from it whatever the flags
//! say. sourcekit-lsp hands the flags to a service of the system that no sandbox around it reaches
//! (macOS), so it is not started, and is given no file, where such files are.

use crate::json::Value;
use crate::lang::config_flag;
use std::path::{Path, PathBuf};

/// Where sourcekit-lsp looks for flags, in the folder of an opened file and in every folder above it
/// up to its workspace (measured with 6.4.4; `.build` and `out` are not searched).
const SWIFT_FLAGS: [&str; 4] = [
    "compile_commands.json",
    "build/compile_commands.json",
    "compile_flags.txt",
    "build/compile_flags.txt",
];
/// The settings of `.sourcekit-lsp/config.json` that name no program, library, flag or folder. A
/// setting that is not here counts as one that does.
const HARMLESS: [&str; 9] = [
    "$schema",
    "backgroundIndexing",
    "backgroundPreparationMode",
    "defaultWorkspaceType",
    "semanticServiceRestartTimeout",
    "sourcekitdRequestTimeout",
    "swiftPublishDiagnosticsDebounceDuration",
    "workDoneProgressDebounceDuration",
    "buildSettingsTimeout",
];

fn harmless(config: &Path) -> bool {
    // Not a pipe or a device: reading it might not end.
    config.is_file()
        && std::fs::read_to_string(config)
            .ok()
            .and_then(|text| crate::json::parse(&text).ok())
            .is_some_and(|value| match value {
                Value::Obj(settings) => settings
                    .iter()
                    .all(|(key, _)| HARMLESS.contains(&key.as_str())),
                _ => false,
            })
}
fn build_server(dir: &Path) -> Option<PathBuf> {
    let file = dir.join("buildServer.json");
    if file.exists() {
        return Some(file);
    }
    std::fs::read_dir(dir.join(".bsp"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
}

/// The project sourcekit-lsp works in. Asked before the server is started and again before it is
/// given a file: these files can appear later, and in a folder below the root.
pub struct Swift {
    root: PathBuf,
    home: PathBuf,
}
impl Swift {
    pub fn new(root: &Path, home: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            home: home.to_path_buf(),
        }
    }
    pub fn check_root(&self) -> Result<(), String> {
        self.check(&self.root)
    }
    pub fn check_file(&self, file: &Path) -> Result<(), String> {
        let inside = file.starts_with(&self.root);
        file.ancestors()
            .skip(1)
            .take_while(|dir| !inside || dir.starts_with(&self.root))
            .try_for_each(|dir| self.check(dir))
    }
    fn check(&self, dir: &Path) -> Result<(), String> {
        let refuse = |file: &Path, what: &str, key: &str| {
            if config_flag(&self.home, key) == Some(true) {
                return Ok(());
            }
            Err(format!(
                "{} {what}; Swift calls are refused here. For projects you trust, write `{key} = true` in {}",
                file.display(),
                self.home.join("config").display()
            ))
        };
        if let Some(file) = build_server(dir) {
            refuse(
                &file,
                "names a build server, a program that sourcekit-lsp would start",
                "swift.use_build_server",
            )?;
        }
        let config = dir.join(".sourcekit-lsp/config.json");
        let flags = SWIFT_FLAGS
            .iter()
            .map(|name| dir.join(name))
            .find(|file| file.exists())
            .or_else(|| (config.exists() && !harmless(&config)).then_some(config));
        match flags {
            Some(file) => refuse(
                &file,
                "sets how sourcekit-lsp compiles, which can make it run programs and libraries of the project",
                "swift.use_project_flags",
            ),
            None => Ok(()),
        }
    }
}

/// Whether the user lets clangd run what a project names.
#[cfg(any(target_os = "macos", windows))]
pub fn clangd_is_free(home: &Path) -> bool {
    config_flag(home, "cpp.use_project_tools") == Some(true)
}

/// clangd in a sandbox of the system in which it starts no process at all and loads libraries only from
/// where systems and toolchains are installed. Everything else is allowed. Programs are not judged by
/// where they lie: a flag can name `/usr/bin/make`, which runs what the project's `Makefile` says.
/// To replace itself by another program (`exec`) starts no process, so shims that do so still work,
/// but not with a program of the project.
#[cfg(target_os = "macos")]
pub fn clangd(
    mut command: crate::lang::ServerCommand,
    root: &Path,
    home: &Path,
) -> Result<crate::lang::ServerCommand, String> {
    use std::process::{Command, Stdio};
    const SANDBOX: &str = "/usr/bin/sandbox-exec";
    if clangd_is_free(home) {
        return Ok(command);
    }
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let mut program = real(&command.program)
        .ok_or_else(|| format!("{} is not there", command.program.display()))?;
    // A shim that asks `xcrun` for the real one; when nothing is cached, that starts `xcodebuild`.
    if program == Path::new("/usr/bin/clangd")
        && let Some(found) = crate::lang::xcrun_find("clangd").and_then(|p| real(&p))
    {
        command.program = found.clone();
        program = found;
    }
    let mut places: Vec<PathBuf> = [
        "/usr",
        "/System",
        "/Library",
        "/Applications",
        "/opt",
        "/nix",
    ]
    .map(PathBuf::from)
    .into();
    // Xcode somewhere else.
    places.extend(real(Path::new("/var/db/xcode_select_link")));
    places.extend(
        std::env::var_os("DEVELOPER_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .and_then(|p| real(&p)),
    );
    places.extend(
        program
            .parent()
            .and_then(Path::parent)
            .and_then(|p| real(&p.join("lib"))),
    );
    // The last rule that fits decides: the project is out, wherever it lies.
    let repository = root.ancestors().find(|p| p.join(".git").exists());
    let project = [Some(root), repository]
        .into_iter()
        .flatten()
        .filter_map(real);
    let mut profile =
        "(version 1)(allow default)(deny process-fork)(deny file-map-executable)".to_owned();
    let mut args = Vec::new();
    let rules = places
        .into_iter()
        .map(|p| ("allow file-map-executable (subpath", p))
        .chain(project.map(|p| ("deny file-map-executable process-exec* (subpath", p)))
        // The user's choice, also when they keep it in this project.
        .chain([("allow process-exec* (literal", program)]);
    for (n, (rule, path)) in rules.enumerate() {
        let path = path
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
        profile += &format!("({rule} (param \"P{n}\")))");
        args.extend(["-D".to_owned(), format!("P{n}={path}")]);
    }
    args.extend(["-p".to_owned(), profile]);
    args.push(command.program.to_string_lossy().into_owned());
    // Inside another sandbox the system refuses to make one, and a script around clangd may need
    // processes of its own.
    let works = Command::new(SANDBOX)
        .args(&args)
        .arg("--version")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())
        .and_then(|out| {
            let why = String::from_utf8_lossy(&out.stderr);
            out.status
                .success()
                .then_some(())
                .ok_or_else(|| why.lines().next().unwrap_or("no reason given").to_owned())
        });
    if let Err(why) = works {
        return Err(format!(
            "{} does not run in the sandbox that keeps it from starting programs of a project ({why}). Name the clangd program itself as `clangd = …` or, for projects you trust, write `cpp.use_project_tools = true` in {}",
            command.program.display(),
            home.join("config").display()
        ));
    }
    // clangd asks `xcrun` for the SDK, which it can no longer start.
    if std::env::var_os("SDKROOT").is_none()
        && let Ok(out) = Command::new("/usr/bin/xcrun")
            .arg("--show-sdk-path")
            .stdin(Stdio::null())
            .output()
        && out.status.success()
    {
        let sdk = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        command.env.push(("SDKROOT", sdk.into()));
    }
    args.extend(command.args);
    Ok(crate::lang::ServerCommand {
        program: SANDBOX.into(),
        args,
        ..command
    })
}

/// Windows: clangd is kept from starting processes from its first moment (`spawn_alone` in `lsp.rs`),
/// but nothing there keeps it from loading a library, so one that a flag can make do that is refused.
#[cfg(windows)]
pub fn clangd(
    command: crate::lang::ServerCommand,
    _root: &Path,
    home: &Path,
) -> Result<crate::lang::ServerCommand, String> {
    if clangd_is_free(home) {
        return Ok(command);
    }
    let why = match loads_libraries(&command.program, home) {
        Ok(false) => return Ok(command),
        Ok(true) => "loads libraries that the flags of a project name (the clangd of the Swift toolchain does), and Windows cannot keep it from that. Name the clangd of LLVM as `clangd = …`".to_owned(),
        Err(e) => format!("could not be asked whether the flags of a project make it load libraries ({e}). If it is a shim that starts the real one, name that as `clangd = …`"),
    };
    Err(format!(
        "{} {why} or, for projects you trust, write `cpp.use_project_tools = true` in {}",
        command.program.display(),
        home.join("config").display()
    ))
}

/// Whether this clangd follows `-fcas-plugin-path`, the one flag known to make a clangd load a
/// library. Those of Apple and swift.org have it, that of LLVM does not (21, 22 and main). It is
/// asked with a file of tocapu's own and a library that is not there.
#[cfg(any(windows, test))]
fn loads_libraries(program: &Path, home: &Path) -> std::io::Result<bool> {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};
    // A folder for each call: two servers can start at once.
    static CALL: AtomicU32 = AtomicU32::new(0);
    let call = CALL.fetch_add(1, Ordering::Relaxed);
    let name = format!("clangd-check-{}-{call}", std::process::id());
    let dir = std::path::absolute(home.join(name))?;
    let ask = || {
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("empty.c");
        std::fs::write(&file, "")?;
        std::fs::write(
            dir.join("compile_flags.txt"),
            "-Xclang\n-fcas-plugin-path\n-Xclang\nno-such-library\n",
        )?;
        let mut command = Command::new(program);
        command
            .arg(format!("--check={}", file.display()))
            .current_dir(&dir)
            .stdin(Stdio::null());
        // As the server is started later: a shim that needs a process of its own fails here.
        #[cfg(windows)]
        {
            command.stdout(Stdio::null()).stderr(Stdio::piped());
            let (child, _job) = crate::lsp::spawn_alone(&mut command, home)?;
            child.wait_with_output()
        }
        #[cfg(not(windows))]
        command.output()
    };
    let out = ask();
    let _ = std::fs::remove_dir_all(&dir);
    let out = out?;
    cas_verdict(&String::from_utf8_lossy(&out.stderr))
        .ok_or_else(|| std::io::Error::other(format!("no clear answer, {}", out.status)))
}
/// It tried to load the library, or does not know the flag. Anything else is no answer, silence least
/// of all: Apple's clangd 2100.1 (Xcode 26.6) loads the library and crashes before it says a word, and
/// that of Xcode 16 finds no error here but loads one when `-fcas-include-tree` stands beside the flag.
#[cfg(any(windows, test))]
fn cas_verdict(answer: &str) -> Option<bool> {
    if answer.contains("CAS cannot be initialized") {
        return Some(true);
    }
    answer
        .lines()
        .any(|l| l.contains("nknown argument") && l.contains("'-fcas-plugin-path'"))
        .then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tocapu-confine-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn files_that_give_sourcekit_lsp_something_to_run() {
        let t = Temp::new("swift");
        let swift = Swift::new(&t.0.join("acme"), &t.0.join("home"));
        let file = t.write("acme/sub/deep/a.swift", "");
        t.write("home/config", "");
        // Above the root nothing is read (measured), nor in other folders.
        t.write("compile_commands.json", "[]");
        t.write("acme/other/compile_commands.json", "[]");
        t.write("acme/out/compile_commands.json", "[]");
        t.write("acme/sub/.bsp/notes.txt", "");
        assert_eq!(swift.check_root(), Ok(()));
        assert_eq!(swift.check_file(&file), Ok(()));
        for (name, key) in [
            ("compile_commands.json", "swift.use_project_flags"),
            ("build/compile_commands.json", "swift.use_project_flags"),
            ("compile_flags.txt", "swift.use_project_flags"),
            ("build/compile_flags.txt", "swift.use_project_flags"),
            (".sourcekit-lsp/config.json", "swift.use_project_flags"),
            ("buildServer.json", "swift.use_build_server"),
            (".bsp/x.json", "swift.use_build_server"),
        ] {
            for dir in ["", "sub/", "sub/deep/"] {
                let bad = t.write(&format!("acme/{dir}{name}"), "[]");
                let error = swift.check_file(&file).unwrap_err();
                // Windows takes both separators, and the names above are joined as they are.
                let plain = |text: &str| text.replace('\\', "/");
                let bad_name = plain(&bad.display().to_string());
                assert!(plain(&error).contains(&bad_name), "{error}");
                assert!(error.contains(&format!("`{key} = true`")), "{error}");
                assert_eq!(swift.check_root().is_err(), dir.is_empty(), "{dir}{name}");
                for other in ["swift.use_project_flags", "swift.use_build_server"] {
                    t.write("home/config", &format!("{other} = true\n"));
                    assert_eq!(swift.check_file(&file).is_ok(), other == key, "{name}");
                }
                t.write("home/config", "");
                std::fs::remove_file(&bad).unwrap();
            }
        }
        assert_eq!(swift.check_file(&file), Ok(()));
    }
    #[test]
    fn what_clangd_says_of_the_flag() {
        for (answer, verdict) in [
            (
                "I[] argv: -Xclang -fcas-plugin-path\nE[] [] Line 1: CAS cannot be initialized from the specified '-fcas-*' options",
                Some(true),
            ),
            (
                "E[] [drv_unknown_argument] Line 1: unknown argument: '-fcas-plugin-path'",
                Some(false),
            ),
            ("I[] Compile command: clang -Xclang -fcas-plugin-path", None),
            ("I[] All checks completed, 0 errors", None),
            ("Unknown command line argument '--check=empty.c'", None),
            ("", None),
        ] {
            assert_eq!(cas_verdict(answer), verdict, "{answer}");
        }
    }
    /// Every clangd of Apple knows the flag, so none may pass, whether it reports the library, crashes
    /// or says nothing. The check itself is for Windows.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_clangd_that_loads_libraries_does_not_pass() {
        let t = Temp::new("cas");
        let clangd = Path::new("/usr/bin/clangd");
        let works = std::process::Command::new(clangd).arg("--version").output();
        if works.is_ok_and(|out| out.status.success()) {
            let answer = loads_libraries(clangd, &t.0);
            println!("{answer:?}");
            assert!(!matches!(answer, Ok(false)));
        }
        assert!(loads_libraries(Path::new("/usr/bin/true"), &t.0).is_err());
        assert!(loads_libraries(&t.0.join("missing"), &t.0).is_err());
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
    }
    #[test]
    fn settings_of_sourcekit_lsp_that_run_nothing() {
        let t = Temp::new("settings");
        for (text, fine) in [
            (r#"{"backgroundIndexing": true, "$schema": "x"}"#, true),
            ("{}", true),
            (r#"{"swiftPM": {"disableSandbox": true}}"#, false),
            (
                r#"{"backgroundIndexing": true, "sourcekitd": {"clientPlugin": "x"}}"#,
                false,
            ),
            (r#"{"somethingNew": 1}"#, false),
            ("// a comment\n{}", false),
            ("[]", false),
            ("", false),
        ] {
            assert_eq!(harmless(&t.write("config.json", text)), fine, "{text}");
        }
        assert!(!harmless(&t.0));
    }
}

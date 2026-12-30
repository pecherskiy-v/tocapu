use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    Go,
    TypeScript,
    Vue,
    Python,
    Cpp,
    Kotlin,
    Swift,
    Php,
    Dart,
    Bash,
}

impl Lang {
    pub const ALL: [Self; 11] = [
        Self::Rust,
        Self::Go,
        Self::TypeScript,
        Self::Vue,
        Self::Python,
        Self::Cpp,
        Self::Kotlin,
        Self::Swift,
        Self::Php,
        Self::Dart,
        Self::Bash,
    ];
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "rs" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some(Self::TypeScript),
            "vue" => Some(Self::Vue),
            "py" | "pyi" => Some(Self::Python),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some(Self::Cpp),
            "kt" | "kts" => Some(Self::Kotlin),
            "swift" => Some(Self::Swift),
            "php" => Some(Self::Php),
            "dart" => Some(Self::Dart),
            "sh" | "bash" => Some(Self::Bash),
            _ => None,
        }
    }
    pub fn language_id(self, path: &Path) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Go => "go",
            Self::Python => "python",
            Self::Cpp => {
                if path.extension().is_some_and(|e| e == "c") {
                    "c"
                } else {
                    "cpp"
                }
            }
            Self::Kotlin => "kotlin",
            Self::Swift => "swift",
            Self::Php => "php",
            Self::Dart => "dart",
            Self::Bash => "shellscript",
            Self::Vue => "vue",
            Self::TypeScript => match path.extension().and_then(|e| e.to_str()) {
                Some("vue") => "vue",
                Some("tsx") => "typescriptreact",
                Some("jsx") => "javascriptreact",
                Some("js" | "mjs" | "cjs") => "javascript",
                _ => "typescript",
            },
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Go => "go",
            Self::TypeScript => "typescript",
            Self::Vue => "vue",
            Self::Python => "python",
            Self::Cpp => "cpp",
            Self::Kotlin => "kotlin",
            Self::Swift => "swift",
            Self::Php => "php",
            Self::Dart => "dart",
            Self::Bash => "bash",
        }
    }
    pub fn display(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::Go => "gopls",
            Self::TypeScript => "typescript-language-server",
            Self::Vue => "vue-language-server",
            Self::Python => "basedpyright",
            Self::Cpp => "clangd",
            Self::Kotlin => "kotlin-lsp",
            Self::Swift => "sourcekit-lsp",
            Self::Php => "intelephense",
            Self::Dart => "dart language-server",
            Self::Bash => "bash-language-server",
        }
    }
    pub fn markers(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["Cargo.toml"],
            Self::Go => &["go.work", "go.mod"],
            Self::TypeScript | Self::Vue => &["tsconfig.json", "jsconfig.json", "package.json"],
            // setup.py, setup.cfg and requirements.txt bound a project only when the folder
            // stands on its own (`python::own_project`): a tool folder inside a repository has
            // them too and is imported as a package.
            Self::Python => &["pyproject.toml", "pyrightconfig.json"],
            Self::Cpp => &[
                "compile_commands.json",
                "compile_flags.txt",
                ".clangd",
                "CMakeLists.txt",
                "meson.build",
                "Makefile",
            ],
            Self::Kotlin => &[
                "settings.gradle.kts",
                "settings.gradle",
                "build.gradle.kts",
                "build.gradle",
                "pom.xml",
            ],
            Self::Swift => &["Package.swift"],
            Self::Php => &["composer.json"],
            Self::Dart => &["pubspec.yaml"],
            // Shell scripts carry no project marker: the root is the server root.
            Self::Bash => &[],
        }
    }
    pub fn limit(self) -> Option<usize> {
        match self {
            Self::Rust => Some(128),
            Self::Go => Some(100),
            _ => None,
        }
    }
}

pub fn config_value(text: &str, key: &str) -> Option<PathBuf> {
    text.lines()
        .filter_map(|line| line.split('#').next()?.split_once('='))
        .find_map(|(k, v)| {
            let v = v.trim().trim_matches('"');
            (k.trim() == key && !v.is_empty()).then(|| PathBuf::from(v))
        })
}
/// A `true` or `false` in the user's config.
pub fn config_flag(home: &Path, key: &str) -> Option<bool> {
    let text = std::fs::read_to_string(home.join("config")).ok()?;
    match config_value(&text, key)?.to_str()? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
pub fn package_bin(text: &str) -> Option<String> {
    let json = crate::json::parse(text).ok()?;
    let bin = json.get("bin")?;
    bin.as_str()
        .or_else(|| bin.str_at("typescript-language-server"))
        .map(str::to_owned)
}
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub tsserver: Option<PathBuf>,
    pub env: Vec<(&'static str, std::ffi::OsString)>,
}
/// An empty or relative entry of PATH means the current directory, which is a project here: a
/// program that lies in a repository must not be started because of its name.
fn on_path(exe: &str) -> Option<PathBuf> {
    in_dirs(&std::env::var_os("PATH")?, exe).next()
}
/// The `shellcheck` of the user's PATH (bash-language-server is given it by its absolute
/// path: a bare name would be looked up in the project's folder on Windows).
pub fn shellcheck() -> Option<PathBuf> {
    on_path(&exe("shellcheck"))
}
pub fn python() -> Option<PathBuf> {
    // The order of basedpyright: on Windows `python3` can be a stub that opens the shop.
    let names: &[&str] = if cfg!(windows) {
        &["python"]
    } else {
        &["python3", "python"]
    };
    names.iter().find_map(|name| on_path(&exe(name)))
}
fn in_dirs(dirs: &std::ffi::OsStr, exe: &str) -> impl Iterator<Item = PathBuf> {
    std::env::split_paths(dirs)
        .filter(|d| d.is_absolute())
        .map(move |d| d.join(exe))
        .filter(|p| p.is_file())
}
fn exe(name: &str) -> String {
    format!("{name}{}", if cfg!(windows) { ".exe" } else { "" })
}
fn node_root(node: &Path, windows: bool) -> Option<PathBuf> {
    let dir = node.parent()?;
    Some(if windows {
        dir.join("node_modules")
    } else {
        dir.join("../lib/node_modules")
    })
}
fn global_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(windows)
        && let Some(app) = std::env::var_os("APPDATA")
    {
        roots.push(PathBuf::from(app).join("npm/node_modules"));
    }
    roots.extend([
        PathBuf::from("/usr/local/lib/node_modules"),
        PathBuf::from("/opt/homebrew/lib/node_modules"),
    ]);
    if let Some(root) = on_path(&exe("node"))
        .and_then(|p| std::fs::canonicalize(p).ok())
        .and_then(|p| node_root(&p, cfg!(windows)))
    {
        roots.push(root);
    }
    roots
}
pub fn vue_package(home: &Path) -> Option<PathBuf> {
    let configured = std::fs::read_to_string(home.join("config"))
        .ok()
        .and_then(|s| config_value(&s, "vue_server"));
    configured
        .or_else(|| {
            global_roots()
                .into_iter()
                .map(|p| p.join("@vue/language-server"))
                .find(|p| p.join("bin/vue-language-server.js").is_file())
        })
        .filter(|p| p.join("bin/vue-language-server.js").is_file())
}
/// The Dart SDK a Flutter install carries: `<flutter>/cache/dart-sdk/bin/dart`.
fn flutter_dart(flutter: &Path) -> Option<PathBuf> {
    let dart = flutter
        .parent()?
        .join("cache")
        .join("dart-sdk")
        .join("bin")
        .join(exe("dart"));
    dart.is_file().then_some(dart)
}
#[cfg(target_os = "macos")]
pub fn xcrun_find(name: &str) -> Option<PathBuf> {
    // The shim that finds the toolchain the user selected (`xcode-select`), never an `xcrun`
    // that `PATH` names in a project; what it prints is a program only as an absolute path
    // of an existing file.
    let output = Command::new("/usr/bin/xcrun")
        .args(["--find", name])
        .output()
        .ok()?;
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    (output.status.success() && path.is_absolute() && path.is_file()).then_some(path)
}
#[cfg(not(target_os = "macos"))]
fn xcrun_find(_name: &str) -> Option<PathBuf> {
    None
}
/// Where the language server for `root` is. `session` is the folder the agent works in.
pub fn locate(
    language: Lang,
    root: &Path,
    session: &Path,
    home: &Path,
) -> Result<ServerCommand, String> {
    let (key, hint) = match language {
        Lang::Rust => ("rust_analyzer", "rustup component add rust-analyzer"),
        Lang::Go => ("gopls", "go install golang.org/x/tools/gopls@latest"),
        Lang::TypeScript => (
            "typescript_server",
            "npm install -g typescript-language-server typescript@6",
        ),
        Lang::Vue => ("vue_server", "npm install -g @vue/language-server"),
        Lang::Python => ("python_server", "uv tool install basedpyright"),
        Lang::Cpp => (
            "clangd",
            "install LLVM (winget install LLVM.LLVM, brew install llvm)",
        ),
        Lang::Kotlin => (
            "kotlin_server",
            "brew install JetBrains/utils/kotlin-lsp, or download it from github.com/Kotlin/kotlin-lsp",
        ),
        Lang::Swift => (
            "sourcekit_lsp",
            "install the Swift toolchain (swift.org/install)",
        ),
        Lang::Php => ("php_server", "npm install -g intelephense"),
        Lang::Dart => (
            "dart_server",
            "install the Flutter or Dart SDK (dart.dev/get-dart)",
        ),
        Lang::Bash => ("bash_server", "npm install -g bash-language-server"),
    };
    let configured = std::fs::read_to_string(home.join("config"))
        .ok()
        .and_then(|s| config_value(&s, key));
    let missing = || {
        format!(
            "{} was not found. Install it with: {hint}",
            language.display()
        )
    };
    #[allow(deprecated)]
    let user_home = std::env::home_dir();
    let mut tsserver = None;
    let mut args = Vec::new();
    let program = match language {
        Lang::Cpp | Lang::Swift | Lang::Kotlin => {
            let name = match language {
                Lang::Cpp => exe("clangd"),
                Lang::Swift => exe("sourcekit-lsp"),
                _ => {
                    args.push("--stdio".into());
                    if cfg!(windows) {
                        "kotlin-lsp.cmd".into()
                    } else {
                        "kotlin-lsp".into()
                    }
                }
            };
            configured
                .filter(|p| p.is_file())
                .or_else(|| on_path(&name))
                .or_else(|| {
                    (language != Lang::Kotlin)
                        .then(|| xcrun_find(&name))
                        .flatten()
                })
                .ok_or_else(missing)?
        }
        Lang::Vue => {
            let ts = locate(Lang::TypeScript, root, session, home)?;
            tsserver = ts.tsserver;
            if tsserver.is_none() {
                return Err("TypeScript's tsserver was not found (TypeScript 7 ships none). Install it with: npm install -g typescript-language-server typescript@6".into());
            }
            let package = vue_package(home).ok_or_else(missing)?;
            args.push(
                package
                    .join("bin/vue-language-server.js")
                    .to_string_lossy()
                    .into_owned(),
            );
            args.push("--stdio".into());
            on_path(&exe("node")).ok_or_else(missing)?
        }
        Lang::TypeScript => {
            let package = configured
                .or_else(|| {
                    global_roots()
                        .into_iter()
                        .map(|p| p.join("typescript-language-server"))
                        .find(|p| p.join("package.json").is_file())
                })
                .ok_or_else(missing)?;
            let bin = std::fs::read_to_string(package.join("package.json"))
                .ok()
                .and_then(|s| package_bin(&s))
                .ok_or_else(missing)?;
            let script = package.join(bin);
            if !script.is_file()
                || script
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("cmd"))
            {
                return Err(missing());
            }
            // Without a path the server takes the project's own TypeScript, which is code from the
            // repository.
            let use_project = config_flag(home, "typescript.use_project") == Some(true);
            let own = use_project.then(|| root.join("node_modules"));
            // `package` can be a link into a store; its neighbours are beside the link or in the store.
            let beside = package.parent().map(Path::to_path_buf);
            // Joined part by part: the server splits this path at the system's separator only, and one it
            // cannot read it drops for the project's own copy, which the guard then refuses.
            tsserver = beside
                .into_iter()
                .chain([package.join(".."), package.join("node_modules")])
                .chain(own)
                .map(|modules| modules.join("typescript").join("lib").join("tsserver.js"))
                .find(|p| p.is_file());
            if tsserver.is_none() && !use_project {
                return Err(format!(
                    "no tsserver.js beside {} (TypeScript 7 ships none). Install it with: npm install -g typescript@6; or, for projects you trust, write `typescript.use_project = true` in {} to run the TypeScript each project brings",
                    package.display(),
                    home.join("config").display()
                ));
            }
            args.push(script.to_string_lossy().into_owned());
            args.push("--stdio".into());
            on_path(&exe("node")).ok_or_else(missing)?
        }
        // Intelephense is an npm package whose server is `node <package>/lib/intelephense.js --stdio`.
        Lang::Php => {
            let script = configured
                .or_else(|| {
                    global_roots()
                        .into_iter()
                        .map(|p| p.join("intelephense"))
                        .find(|p| p.join("lib/intelephense.js").is_file())
                })
                .map(|p| p.join("lib/intelephense.js"))
                .filter(|p| p.is_file())
                .ok_or_else(missing)?;
            args.push(script.to_string_lossy().into_owned());
            args.push("--stdio".into());
            on_path(&exe("node")).ok_or_else(missing)?
        }
        // `dart language-server --protocol=lsp`; the SDK may be the one behind a `flutter` on PATH.
        Lang::Dart => {
            // The server runs the plugins the project's analysis_options.yaml names (dart.rs).
            if let Some(why) = crate::dart::refusal(root, home) {
                return Err(why);
            }
            args.push("language-server".into());
            args.push("--protocol=lsp".into());
            configured
                .filter(|p| p.is_file())
                .or_else(|| on_path(&exe("dart")))
                .or_else(|| {
                    on_path(if cfg!(windows) {
                        "flutter.bat"
                    } else {
                        "flutter"
                    })
                    .and_then(|f| flutter_dart(&f))
                })
                .ok_or_else(missing)?
        }
        // bash-language-server is an npm package started through node: `<package>/out/cli.js start`.
        Lang::Bash => {
            let package = configured
                .or_else(|| {
                    global_roots()
                        .into_iter()
                        .map(|p| p.join("bash-language-server"))
                        .find(|p| p.join("out/cli.js").is_file())
                })
                .filter(|p| p.join("out/cli.js").is_file())
                .ok_or_else(missing)?;
            args.push(package.join("out/cli.js").to_string_lossy().into_owned());
            args.push("start".into());
            on_path(&exe("node")).ok_or_else(missing)?
        }
        Lang::Rust => {
            let rustup = rustup();
            // Whichever analyzer runs, it starts the `cargo` and `rustc` of this toolchain.
            if config_flag(home, "rust.use_project_toolchain") != Some(true)
                && let Some(toolchain) = rustup
                    .as_ref()
                    .and_then(|rustup| project_toolchain(rustup, root, session))
            {
                return Err(format!(
                    "the project's rust-toolchain file names a toolchain inside the project ({}); nothing of it is started. For projects you trust, write `rust.use_project_toolchain = true` in {}",
                    toolchain.display(),
                    home.join("config").display()
                ));
            }
            match configured.filter(|p| p.is_file()) {
                Some(program) => program,
                None => rust_analyzer(rustup.as_deref(), root)?,
            }
        }
        Lang::Go => configured
            .filter(|p| p.is_file())
            .or_else(|| {
                let name = exe("gopls");
                std::env::var_os("GOBIN")
                    .map(PathBuf::from)
                    .into_iter()
                    .chain(std::env::var_os("GOPATH").map(|p| PathBuf::from(p).join("bin")))
                    .chain(user_home.as_ref().map(|p| p.join("go/bin")))
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(&name))
                    .find(|p| p.is_file())
                    .or_else(|| on_path(&name))
            })
            .ok_or_else(missing)?,
        Lang::Python => {
            args.push("--stdio".into());
            configured
                .filter(|p| p.is_file())
                .or_else(|| {
                    ["basedpyright-langserver", "pyright-langserver"]
                        .into_iter()
                        .find_map(|n| {
                            let name = exe(n);
                            user_home
                                .as_ref()
                                .map(|p| p.join(".local/bin").join(&name))
                                .filter(|p| p.is_file())
                                .or_else(|| on_path(&name))
                        })
                })
                .ok_or_else(missing)?
        }
    };
    let env = match language {
        Lang::TypeScript | Lang::Vue
            if config_flag(home, "typescript.use_project") != Some(true) =>
        {
            let vue = vue_package(home);
            let server = args.first().map(PathBuf::from);
            let typescript = tsserver.as_ref().and_then(|p| p.parent()?.parent());
            let packages = [
                server.as_deref().and_then(package_of),
                typescript,
                vue.as_deref(),
            ];
            node_guard(home, packages.into_iter().flatten())?
        }
        Lang::Python if config_flag(home, "python.use_project") != Some(true) => {
            vec![(crate::python::ENV, root.join(".venv").into())]
        }
        // The server runs no `pub` command for the project (the hooks of a package are code
        // too); a plain open did not run one in 3.14, measured.
        Lang::Dart => vec![("DART_SERVER_DISABLE_PUB_COMMAND", "true".into())],
        _ => Vec::new(),
    };
    Ok(ServerCommand {
        program,
        args,
        tsserver,
        env,
    })
}
/// Absolute, because Node runs in the project.
fn guard_file(home: &Path) -> Result<PathBuf, String> {
    std::path::absolute(home.join("node-guard.js")).map_err(|e| e.to_string())
}
/// Written when a server starts, not when `tocapu doctor` looks where it is.
pub fn write_node_guard(home: &Path) -> Result<(), String> {
    let guard = guard_file(home)?;
    let text = include_str!("node_guard.js");
    let there = || std::fs::read_to_string(&guard).is_ok_and(|s| s == text);
    if !there()
        && let Err(e) = crate::agents::write_file(&guard, text)
        // Another server that starts at the same time may have written it.
        && !there()
    {
        return Err(format!("cannot write {}: {e}", guard.display()));
    }
    Ok(())
}
fn package_of(file: &Path) -> Option<&Path> {
    file.ancestors()
        .skip(1)
        .find(|p| p.join("package.json").is_file())
}
/// Makes Node load only code of the given packages and of what is installed beside them (the user's
/// global packages, where npm and yarn may put what the servers need): a project can
/// name modules in its `tsconfig.json` (`vueCompilerOptions.plugins`), and the Vue tools run them.
fn node_guard<'a>(
    home: &Path,
    packages: impl Iterator<Item = &'a Path>,
) -> Result<Vec<(&'static str, std::ffi::OsString)>, String> {
    let roots = packages.map(|package| {
        let real = crate::tools::canonical(package).unwrap_or_else(|_| package.to_path_buf());
        // The outermost `node_modules` holds the packages it needs, in a store of pnpm too.
        real.ancestors()
            .filter(|p| p.file_name().is_some_and(|name| name == "node_modules"))
            .last()
            .unwrap_or(&real)
            .to_path_buf()
    });
    let roots = std::env::join_paths(roots).map_err(|e| e.to_string())?;
    let guard = guard_file(home)?;
    let path = guard
        .to_string_lossy()
        .replace('\\', "/")
        .replace('"', "\\\"");
    // What the user has there comes first and stays free.
    let mut options = std::env::var_os("NODE_OPTIONS").unwrap_or_default();
    options.push(format!(" --require \"{path}\""));
    Ok(vec![
        ("NODE_OPTIONS", options),
        ("TOCAPU_NODE_ROOTS", roots),
    ])
}

pub fn no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// Whether `path` lies in one of the folders. A folder that holds the user's home is no project, even
/// with a `.git` of its own (dotfiles).
fn inside<'a>(
    path: &Path,
    folders: impl Iterator<Item = &'a Path>,
    user_home: Option<&Path>,
) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else {
        return true;
    };
    let user_home = user_home.and_then(|p| std::fs::canonicalize(p).ok());
    folders
        .filter_map(|folder| std::fs::canonicalize(folder).ok())
        .filter(|folder| !user_home.as_ref().is_some_and(|h| h.starts_with(folder)))
        .any(|folder| path.starts_with(folder))
}
/// The toolchain and the file that names it, from an answer of `rustup show active-toolchain`, if it
/// was chosen by a path: `/a/tc (overridden by '/a/rust-toolchain.toml')`. rustup takes no relative
/// path there (1.29). A toolchain with a name is one the user installed or linked.
fn toolchain_path(answer: &str) -> Option<(PathBuf, Option<PathBuf>)> {
    let line = answer.lines().next()?.trim();
    let (path, file) = match line.split_once(" (overridden by '") {
        Some((path, file)) => (path, file.strip_suffix("')").map(PathBuf::from)),
        None => (line.rsplit_once(" (").map_or(line, |(path, _)| path), None),
    };
    let path = PathBuf::from(path);
    path.is_absolute().then_some((path, file))
}
/// The toolchain of this folder if it is a part of the project.
fn project_toolchain(rustup: &Path, root: &Path, session: &Path) -> Option<PathBuf> {
    let (toolchain, file) =
        toolchain_path(&ask_rustup(rustup, root, &["show", "active-toolchain"])?)?;
    let repository = root.ancestors().find(|p| p.join(".git").exists());
    let folders = [
        Some(root),
        Some(session),
        repository,
        file.as_deref().and_then(Path::parent),
    ];
    #[allow(deprecated)]
    let user_home = std::env::home_dir();
    inside(
        &toolchain,
        folders.into_iter().flatten(),
        user_home.as_deref(),
    )
    .then_some(toolchain)
}
/// rustup puts itself in place of every tool; started in a project, it runs the tool of the toolchain
/// that the project names, wherever that is.
fn rustup_proxy(program: &Path, rustup: &Path) -> bool {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    size(program).is_some() && size(program) == size(rustup)
}
fn cargo_bin() -> Option<PathBuf> {
    #[allow(deprecated)]
    std::env::home_dir().map(|home| home.join(".cargo").join("bin"))
}
fn rustup() -> Option<PathBuf> {
    // An agent started from the desktop may have no ~/.cargo/bin in its PATH.
    on_path(&exe("rustup")).or_else(|| {
        let path = cargo_bin()?.join(exe("rustup"));
        path.is_file().then_some(path)
    })
}
fn rust_analyzer(rustup: Option<&Path>, root: &Path) -> Result<PathBuf, String> {
    // The rust-analyzer of the toolchain that rustup chooses for this folder.
    let chosen = rustup
        .and_then(|rustup| ask_rustup(rustup, root, &["which", "rust-analyzer"]))
        .map(|answer| PathBuf::from(answer.trim()))
        .filter(|path| path.is_file());
    if let Some(path) = chosen {
        return Ok(path);
    }
    let name = exe("rust-analyzer");
    cargo_bin()
        .map(|dir| dir.join(&name))
        .filter(|p| p.is_file())
        .into_iter()
        .chain(in_dirs(
            &std::env::var_os("PATH").unwrap_or_default(),
            &name,
        ))
        .find(|p| !rustup.is_some_and(|r| rustup_proxy(p, r)))
        .ok_or_else(|| {
            "rust-analyzer was not found. Install it with: rustup component add rust-analyzer"
                .into()
        })
}
/// What rustup answers in this folder, if it succeeds.
fn ask_rustup(rustup: &Path, root: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(rustup);
    cmd.args(args)
        .current_dir(root)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    no_window(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                use std::io::Read;
                let mut output = String::new();
                child.stdout.take()?.read_to_string(&mut output).ok()?;
                return status.success().then_some(output);
            }
            Ok(None) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extensions_and_ids() {
        for (ext, lang, id) in [
            ("rs", Lang::Rust, "rust"),
            ("go", Lang::Go, "go"),
            ("ts", Lang::TypeScript, "typescript"),
            ("vue", Lang::Vue, "vue"),
            ("tsx", Lang::TypeScript, "typescriptreact"),
            ("jsx", Lang::TypeScript, "javascriptreact"),
            ("js", Lang::TypeScript, "javascript"),
            ("mjs", Lang::TypeScript, "javascript"),
            ("cjs", Lang::TypeScript, "javascript"),
            ("mts", Lang::TypeScript, "typescript"),
            ("cts", Lang::TypeScript, "typescript"),
            ("py", Lang::Python, "python"),
            ("pyi", Lang::Python, "python"),
            ("c", Lang::Cpp, "c"),
            ("h", Lang::Cpp, "cpp"),
            ("cc", Lang::Cpp, "cpp"),
            ("cpp", Lang::Cpp, "cpp"),
            ("cxx", Lang::Cpp, "cpp"),
            ("hpp", Lang::Cpp, "cpp"),
            ("hh", Lang::Cpp, "cpp"),
            ("hxx", Lang::Cpp, "cpp"),
            ("kt", Lang::Kotlin, "kotlin"),
            ("kts", Lang::Kotlin, "kotlin"),
            ("swift", Lang::Swift, "swift"),
            ("php", Lang::Php, "php"),
            ("dart", Lang::Dart, "dart"),
            ("sh", Lang::Bash, "shellscript"),
            ("bash", Lang::Bash, "shellscript"),
        ] {
            let path = PathBuf::from(format!("file.{ext}"));
            assert_eq!(Lang::from_path(&path), Some(lang));
            assert_eq!(lang.language_id(&path), id);
        }
        assert_eq!(Lang::from_path(Path::new("a.txt")), None);
        assert_eq!(Lang::TypeScript.language_id(Path::new("a.vue")), "vue");
    }
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tocapu-lang-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn programs_come_only_from_absolute_folders() {
        let dir = temp("path");
        std::fs::write(dir.join("gopls"), "").unwrap();
        // `Cargo.toml` lies in the current directory of the tests, as a planted program would.
        for entries in [
            vec![PathBuf::new()],
            vec![".".into()],
            vec!["src/..".into()],
        ] {
            let path = std::env::join_paths(entries).unwrap();
            assert!(Path::new("Cargo.toml").is_file());
            assert_eq!(in_dirs(&path, "Cargo.toml").next(), None, "{path:?}");
        }
        let path = std::env::join_paths([PathBuf::new(), dir.clone()]).unwrap();
        assert_eq!(in_dirs(&path, "gopls").next(), Some(dir.join("gopls")));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_toolchain_of_the_project_is_known() {
        let dir = temp("repo");
        for sub in [
            "home/repo/crates/one",
            "home/repo/tc",
            "home/tc",
            "home/.git",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let home = dir.join("home");
        let one = home.join("repo/crates/one");
        let repo = home.join("repo");
        let known = |path: &str, folders: &[&PathBuf]| {
            inside(
                &dir.join(path),
                folders.iter().map(|p| p.as_path()),
                Some(&home),
            )
        };
        // The crate is the root; the toolchain file or the session's folder is above it.
        assert!(!known("home/repo/tc", &[&one]));
        assert!(known("home/repo/tc", &[&one, &repo]));
        // `.git` in the user's home makes it no project.
        assert!(!known("home/tc", &[&one, &repo, &home, &dir]));
        assert!(known("home/repo/none", &[&one]));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn rustup_tells_a_toolchain_named_by_path() {
        for named in [
            "stable-aarch64-apple-darwin (default)\n",
            "mine (overridden by '/p/rust-toolchain.toml')\n",
            "",
        ] {
            assert_eq!(toolchain_path(named), None, "{named}");
        }
        let root = if cfg!(windows) { "C:/p" } else { "/p" };
        assert_eq!(
            toolchain_path(&format!(
                "{root}/a (b)/tc (overridden by '{root}/a (b)/rust-toolchain.toml')\n"
            )),
            Some((
                PathBuf::from(format!("{root}/a (b)/tc")),
                Some(PathBuf::from(format!("{root}/a (b)/rust-toolchain.toml")))
            ))
        );
        assert_eq!(
            toolchain_path(&format!("{root}/tc (some new reason)")),
            Some((PathBuf::from(format!("{root}/tc")), None))
        );
    }
    #[test]
    fn node_loads_no_code_of_the_project() {
        let Some(node) = on_path(&exe("node")) else {
            return;
        };
        let dir = temp("guard it");
        let package = dir.join("global/node_modules/server");
        let project = dir.join("project");
        for folder in [&package, &dir.join("global/node_modules/other"), &project] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).unwrap();
        write(
            "global/node_modules/other/index.js",
            "module.exports = 'other'",
        );
        write("project/plugin.js", "module.exports = 'plugin'");
        write("project/package.json", r#"{"version":"3"}"#);
        write(
            "global/node_modules/server/main.js",
            "const load = (f) => { try { return require(f) } catch (e) { return e.message } };
             console.log(load('other'));
             console.log(load(process.cwd() + '/package.json').version);
             console.log(load(process.cwd() + '/plugin.js'));
             if (!process.argv[2]) require('child_process').fork(__filename, ['child']);",
        );
        let home = dir.join("home");
        let env = node_guard(&home, [package.as_path()].into_iter()).unwrap();
        assert!(!home.exists());
        write_node_guard(&home).unwrap();
        let out = Command::new(node)
            .arg(package.join("main.js"))
            .current_dir(&project)
            .envs(env)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{out:?}");
        // The second three come from a child process, as tsserver is.
        for part in lines.chunks(3) {
            assert_eq!(part[..2], ["other", "3"]);
            assert!(part[2].contains("typescript.use_project = true"), "{text}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn typescript_is_found_beside_a_link_into_a_store() {
        if on_path(&exe("node")).is_none() {
            return;
        }
        let dir = temp("store");
        let store = dir.join("store/typescript-language-server");
        let lib = dir.join("global/typescript/lib");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(store.join("package.json"), r#"{"bin":"cli.js"}"#).unwrap();
        std::fs::write(store.join("cli.js"), "").unwrap();
        std::fs::write(lib.join("tsserver.js"), "").unwrap();
        let link = dir.join("global/typescript-language-server");
        std::os::unix::fs::symlink(&store, &link).unwrap();
        std::fs::write(
            dir.join("config"),
            format!("typescript_server = {}\n", link.display()),
        )
        .unwrap();
        let found = locate(Lang::TypeScript, &dir, &dir, &dir).unwrap();
        assert_eq!(found.tsserver, Some(lib.join("tsserver.js")));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_rustup_proxy_is_known() {
        let dir = temp("proxy");
        for (name, text) in [
            ("rustup", "rustup"),
            ("proxy", "rustup"),
            ("real", "analyzer"),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let rustup = dir.join("rustup");
        assert!(rustup_proxy(&dir.join("proxy"), &rustup));
        assert!(!rustup_proxy(&dir.join("real"), &rustup));
        assert!(!rustup_proxy(&dir.join("none"), &dir.join("none")));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn the_projects_dart_plugins_need_the_users_word() {
        let dir = temp("dart");
        let config = dir.join("config");
        std::fs::write(&config, "").unwrap();
        let call = |root: &Path| locate(Lang::Dart, root, &dir, &dir);
        // No plugins: the server is looked for as usual (found or not).
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("pubspec.yaml"), "name: plain\n").unwrap();
        std::fs::write(
            plain.join("analysis_options.yaml"),
            "include: package:flutter_lints/flutter.yaml\n",
        )
        .unwrap();
        assert!(
            !call(&plain)
                .err()
                .unwrap_or_default()
                .contains("dart.use_project_plugins")
        );
        std::fs::write(
            plain.join("analysis_options.yaml"),
            "plugins:\n  custom_lint:\n    path: ../custom_lint\n",
        )
        .unwrap();
        for extra in ["", "dart.use_project_plugins = false\n"] {
            std::fs::write(&config, extra).unwrap();
            let error = call(&plain).err().unwrap();
            assert!(error.contains("names `plugins` on line 1"), "{error}");
            assert!(
                error.contains("`dart.use_project_plugins = true`"),
                "{error}"
            );
            assert!(error.contains(&config.display().to_string()), "{error}");
        }
        std::fs::write(&config, "dart.use_project_plugins = true\n").unwrap();
        let error = call(&plain).err().unwrap_or_default();
        assert!(!error.contains("dart.use_project_plugins"), "{error}");
        // A project without plugins gets the server with `pub` off.
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        if let Ok(command) = call(&other) {
            assert!(
                command
                    .env
                    .iter()
                    .any(|e| e.0 == "DART_SERVER_DISABLE_PUB_COMMAND" && e.1 == "true")
            );
        }
    }

    #[test]
    fn the_projects_typescript_needs_the_users_word() {
        let dir = temp("ts");
        let package = dir.join("global/typescript-language-server");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("package.json"), r#"{"bin":"cli.js"}"#).unwrap();
        std::fs::write(package.join("cli.js"), "").unwrap();
        let config = format!("typescript_server = {}\n", package.display());
        let write = |extra: &str| {
            std::fs::write(dir.join("config"), format!("{config}{extra}")).unwrap();
            locate(Lang::TypeScript, &dir, &dir, &dir)
        };
        if on_path(&exe("node")).is_none() {
            return;
        }
        for extra in ["", "typescript.use_project = false\n"] {
            let error = write(extra).err().unwrap();
            assert!(error.contains("typescript.use_project = true"), "{error}");
        }
        assert!(
            write("typescript.use_project = true\n")
                .unwrap()
                .tsserver
                .is_none()
        );
        // The project's own copy, which Vue needs by its path.
        let own = dir.join("node_modules/typescript/lib");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("tsserver.js"), "").unwrap();
        assert!(write("").is_err());
        let found = write("typescript.use_project = true\n").unwrap().tsserver;
        assert_eq!(found, Some(own.join("tsserver.js")));
        let guarded = |extra: &str| {
            write(extra)
                .unwrap()
                .env
                .iter()
                .any(|e| e.0 == "NODE_OPTIONS")
        };
        assert!(!guarded("typescript.use_project = true\n"));
        let lib = dir.join("global/typescript/lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("tsserver.js"), "").unwrap();
        // As text: paths compare equal whatever their separators, but the server splits this one.
        let found = write("").unwrap().tsserver.unwrap();
        let tail: PathBuf = ["typescript", "lib", "tsserver.js"].iter().collect();
        let (found, tail) = (found.to_str().unwrap(), tail.to_str().unwrap());
        assert!(found.ends_with(tail), "{found}");
        assert!(guarded(""));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn node_global_root() {
        assert_eq!(
            node_root(Path::new("/opt/node/bin/node"), false),
            Some(PathBuf::from("/opt/node/bin/../lib/node_modules"))
        );
        assert_eq!(
            node_root(Path::new("/node/node.exe"), true),
            Some(PathBuf::from("/node/node_modules"))
        );
    }
    #[test]
    fn flutter_sdk_dart() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-tmp")
            .join(format!("flutter-{}", std::process::id()));
        let flutter = base.join("flutter").join("bin").join("flutter");
        assert_eq!(flutter_dart(&flutter), None);
        let dart = base
            .join("flutter/bin/cache/dart-sdk/bin")
            .join(exe("dart"));
        std::fs::create_dir_all(dart.parent().unwrap()).unwrap();
        std::fs::write(&dart, "").unwrap();
        assert_eq!(flutter_dart(&flutter), Some(dart));
        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn config_and_package_bins() {
        assert_eq!(
            config_value("# comment\ngopls = /some/path # comment\n", "gopls"),
            Some(PathBuf::from("/some/path"))
        );
        assert_eq!(config_value("other=x", "gopls"), None);
        assert_eq!(
            package_bin(r#"{"bin":"cli.js"}"#).as_deref(),
            Some("cli.js")
        );
        assert_eq!(
            package_bin(r#"{"bin":{"typescript-language-server":"lib/cli.js"}}"#).as_deref(),
            Some("lib/cli.js")
        );
    }
}

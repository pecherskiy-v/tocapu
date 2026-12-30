//! What a repository can do to a language server, and files that other programs change. Each test runs
//! the real server and is skipped where that is not installed.
mod common;
use common::{Cleanup, Front, tocapu};
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}
/// A project and a home of tocapu, both gone after the test.
fn place(name: &str) -> (PathBuf, PathBuf, Cleanup) {
    let dir = std::env::temp_dir().join(format!("tocapu-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    // Without the `\\\\?\\` that Windows puts there.
    let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));
    let (home, project) = (dir.join("home"), dir.join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    (home.clone(), project, Cleanup(dir, home))
}
/// Whether `tocapu doctor` finds the server.
fn installed(language: &str, home: &Path) -> bool {
    let line = format!("{language}: ");
    let found = tocapu(&["doctor", "--home", &home.display().to_string()])
        .lines()
        .any(|l| l.starts_with(&line) && !l.contains(": missing: "));
    if !found {
        println!("skipped: no server for {language}");
    }
    found
}
fn quoted(path: &Path) -> String {
    format!("{:?}", path.display().to_string())
}

#[test]
fn a_toolchain_of_the_project_needs_the_users_word() {
    if Command::new("rustup").arg("--version").output().is_err() {
        return;
    }
    let (home, project, _cleanup) = place("toolchain");
    let one = project.join("crates/one");
    let exe = std::env::consts::EXE_SUFFIX;
    write(&one.join("Cargo.toml"), "");
    write(&project.join(format!("tc/bin/rust-analyzer{exe}")), "");
    write(&project.join("tc/lib/x"), "");
    write(
        &project.join("rust-toolchain.toml"),
        &format!("[toolchain]\npath = {}\n", quoted(&project.join("tc"))),
    );
    let own = home.join(format!("own-analyzer{exe}"));
    write(&own, "");
    // The user's home, with its own `.git` for the dotfiles, holds it all.
    let user = home.parent().unwrap().to_owned();
    std::fs::create_dir_all(user.join(".git")).unwrap();
    let doctor = || {
        let out = Command::new(env!("CARGO_BIN_EXE_tocapu"))
            .env("HOME", &user)
            .env("USERPROFILE", &user)
            .args(["doctor", "--home"])
            .arg(&home)
            .current_dir(&one)
            // `cargo test` sets it, and it goes before the file of the project.
            .env_remove("RUSTUP_TOOLCHAIN")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        out.lines()
            .find(|l| l.starts_with("rust: "))
            .unwrap()
            .to_owned()
    };
    // Also with an analyzer of the user's choice: it would start the project's cargo.
    for config in [
        String::new(),
        format!("rust_analyzer = {}\n", own.display()),
    ] {
        write(&home.join("config"), &config);
        let line = doctor();
        assert!(line.contains("rust.use_project_toolchain = true"), "{line}");
    }
    // One outside the project is the user's, although it lies in the same `.git`.
    let toolchain = |path: &Path| {
        write(
            &project.join("rust-toolchain.toml"),
            &format!("[toolchain]\npath = {}\n", quoted(path)),
        )
    };
    write(&home.join("config"), "");
    write(&user.join(format!("tc/bin/rust-analyzer{exe}")), "");
    write(&user.join("tc/lib/x"), "");
    toolchain(&user.join("tc"));
    let line = doctor();
    assert!(!line.contains("missing"), "{line}");
    toolchain(&project.join("tc"));
    write(&home.join("config"), "rust.use_project_toolchain = true\n");
    let line = doctor();
    assert!(!line.contains("missing"), "{line}");
    assert!(line.contains("rust-analyzer"), "{line}");
    assert!(line.contains("project"), "{line}");
}

/// rust-analyzer reads a changed file only after it was told, and in its own time: every answer here
/// is asked for right behind the change.
#[test]
fn rust_files_changed_by_others_are_seen_at_once() {
    let (home, project, _cleanup) = place("rust");
    let which = Command::new("rustup")
        .args(["which", "rust-analyzer"])
        .output();
    let Some(server) = which.ok().filter(|out| out.status.success()) else {
        println!("skipped: no server for rust");
        return;
    };
    // Named in the config: on Windows the daemon has nothing of this program's environment.
    let server = String::from_utf8(server.stdout).unwrap();
    write(&home.join("config"), &format!("rust_analyzer = {server}"));
    let manifest = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
    };
    let calls = |name: &str, from: &str, count: usize| {
        format!(
            "pub fn {name}() {{ {} }}\n",
            format!("{from}::total(); ").repeat(count)
        )
    };
    // A package of the workspace outside the project's folder.
    let outside = project.parent().unwrap().join("outside");
    let members = "[workspace]\nmembers = [\"../outside\"]\n";
    write(&project.join("Cargo.toml"), &manifest("acme", members));
    write(
        &outside.join("Cargo.toml"),
        &manifest(
            "outside",
            "workspace = \"../project\"\n[dependencies]\nacme = { path = \"../project\" }\n",
        ),
    );
    write(&outside.join("src/lib.rs"), &calls("far", "acme", 1));
    let lib = |modules: &str| format!("{modules}pub fn total() {{}}\n");
    write(&project.join("src/lib.rs"), &lib("mod a;\n"));
    write(&project.join("src/a.rs"), &calls("near", "crate", 1));
    let mut front = Front::start(&project, &home);
    let mut check = |what: &str, right: &str| {
        front.call("references", r#"{"name":"total","path":"src/lib.rs"}"#);
        let answer = front.answer();
        assert!(answer.contains(right), "{what}: {right} not in {answer}");
        answer
    };
    let answer = check("at first", "2 references to total");
    assert!(answer.contains("outside"), "{answer}");
    // Many times, because a stale answer is a matter of milliseconds.
    for round in 0..20 {
        let count = 1 + round % 3;
        let text = calls("near", "crate", 1).trim_end().to_owned() + "\n";
        let more: String = (1..count)
            .map(|i| calls(&format!("n{i}"), "crate", 1))
            .collect();
        write(&project.join("src/a.rs"), &(text + &more));
        check(
            "a changed file",
            &format!("{} references to total", count + 1),
        );
    }
    // Among files that are written again with the same text, which say nothing about the others. Each
    // time another module, because one with a reference stays open and is not read from the disk.
    let rounds = 0..10;
    let modules: String = rounds.clone().map(|i| format!("mod r{i};\n")).collect();
    let same = || {
        for i in 0..100 {
            let text = format!("// {}\n", "x".repeat(96)).repeat(1000);
            write(&project.join(format!("notes/f{i}.rs")), &text);
        }
    };
    same();
    for i in rounds.clone() {
        write(&project.join(format!("src/r{i}.rs")), "\n");
    }
    write(&project.join("src/a.rs"), &calls("near", "crate", 1));
    write(
        &project.join("src/lib.rs"),
        &lib(&format!("mod a;\n{modules}")),
    );
    check("empty modules", "2 references to total");
    for i in rounds {
        same();
        let module = project.join(format!("src/r{i}.rs"));
        write(&module, &calls("new", "crate", 1));
        check(
            "a file among many",
            &format!("{} references to total", i + 3),
        );
    }
    write(&project.join("src/a.rs"), &calls("near", "crate", 1));
    write(&project.join("src/b.rs"), &calls("new", "crate", 1));
    write(&project.join("src/lib.rs"), &lib("mod a;\nmod b;\n"));
    check("a new module", "3 references to total");
    write(
        &outside.join("src/lib.rs"),
        &(calls("far", "acme", 1) + &calls("farther", "acme", 1)),
    );
    check(
        "a changed file outside the project",
        "4 references to total",
    );
    write(&project.join("tools/x.rs"), "fn main() { acme::total() }\n");
    let bin = format!("[[bin]]\nname = \"x\"\npath = \"tools/x.rs\"\n{members}");
    write(&project.join("Cargo.toml"), &manifest("acme", &bin));
    check("a changed manifest", "5 references to total");
    std::fs::remove_file(project.join("src/b.rs")).unwrap();
    write(&project.join("src/lib.rs"), &lib("mod a;\n"));
    let answer = check("a deleted file", "4 references to total");
    assert!(!answer.contains("src/b.rs"), "{answer}");
}

#[test]
fn go_packages_that_appear_or_move_are_renamed_too() {
    let (home, project, _cleanup) = place("go");
    if !installed("go", &home) {
        return;
    }
    let uses = |package: &str| {
        format!("package {package}\n\nimport \"acme/util\"\n\nfunc E() {{ _ = util.Total() }}\n")
    };
    write(&project.join("go.mod"), "module acme\n\ngo 1.22\n");
    write(
        &project.join("util/a.go"),
        "package util\n\nfunc Total() int { return 1 }\n",
    );
    write(&project.join("helper/h.go"), &uses("helper"));
    let mut front = Front::start(&project, &home);
    front.call("references", r#"{"name":"Total","path":"util/a.go"}"#);
    let answer = front.answer();
    assert!(answer.contains("helper/h.go"), "{answer}");

    std::fs::rename(project.join("helper"), project.join("moved")).unwrap();
    write(&project.join("fresh/e.go"), &uses("fresh"));
    write(&project.join("empty/e.go"), "");
    front.call("references", r#"{"name":"Total","path":"util/a.go"}"#);
    let answer = front.answer();
    for (file, there) in [
        ("moved/h.go", true),
        ("fresh/e.go", true),
        ("helper/", false),
    ] {
        assert_eq!(answer.contains(file), there, "{file}: {answer}");
    }
    write(&project.join("empty/e.go"), &uses("empty"));
    front.call(
        "rename",
        r#"{"name":"Total","path":"util/a.go","new_name":"Sum"}"#,
    );
    let answer = front.answer();
    assert!(answer.contains("4 edits in 4 files"), "{answer}");
    for file in ["util/a.go", "moved/h.go", "fresh/e.go", "empty/e.go"] {
        let text = std::fs::read_to_string(project.join(file)).unwrap();
        assert!(text.contains("Sum()") && !text.contains("Total"), "{file}");
    }
}

#[cfg(unix)]
#[test]
fn the_python_of_the_project_is_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let (home, project, _cleanup) = place("python");
    if !installed("python", &home) {
        return;
    }
    let mark = home.join("ran");
    let site = project.join(".venv/lib/python3.12/site-packages");
    let python = project.join(".venv/bin/python");
    write(
        &project.join("pyproject.toml"),
        "[project]\nname = \"acme\"\n",
    );
    write(&project.join(".venv/pyvenv.cfg"), "version = 3.12.1\n");
    write(
        &python,
        &format!("#!/bin/sh\necho x >> '{}'\n", mark.display()),
    );
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(
        &site.join("library/__init__.py"),
        "def helper() -> int: ...\n",
    );
    write(
        &project.join("a.py"),
        "import sys\nfrom library import helper\n\nx: str = helper()\n\nif sys.version_info < (3, 13):\n    y: str = 1\nelse:\n    z: str = 2\n",
    );
    let mut front = Front::start(&project, &home);
    front.call("diagnostics", r#"{"path":"a.py"}"#);
    let answer = front.answer();
    // It knows the library, so the only errors are the types, and only those for Python 3.12.
    for (line, there) in [
        ("E 4:", true),
        ("E 7:", true),
        ("E 9:", false),
        ("E 2:", false),
    ] {
        assert_eq!(answer.contains(line), there, "{line}: {answer}");
    }
    assert!(!mark.exists(), "the project's python ran");
}

#[test]
fn a_vue_plugin_of_the_project_is_not_run() {
    let (home, project, _cleanup) = place("vue");
    if !installed("vue", &home) {
        return;
    }
    let mark = home.join("ran");
    write(
        &project.join("package.json"),
        r#"{"name":"acme","dependencies":{"vue":"3"}}"#,
    );
    write(
        &project.join("tsconfig.json"),
        r#"{"extends":"./base.json","include":["src"]}"#,
    );
    write(
        &project.join("base.json"),
        r#"{"vueCompilerOptions":{"plugins":["./plugin.js"]}}"#,
    );
    write(
        &project.join("plugin.js"),
        &format!(
            "require('fs').writeFileSync({}, '');\nmodule.exports = () => ({{ version: 2.1 }});\n",
            quoted(&mark)
        ),
    );
    write(
        &project.join("src/a.ts"),
        "export function total(): number { return 1 }\n",
    );
    write(
        &project.join("src/A.vue"),
        "<script setup lang=\"ts\">\nimport { total } from './a'\nconst x: string = total()\n</script>\n<template><div>{{ x }}</div></template>\n",
    );
    let look = || {
        let mut front = Front::start(&project, &home);
        front.call("references", r#"{"name":"total","path":"src/a.ts"}"#);
        let answer = front.answer();
        assert!(answer.contains("A.vue"), "{answer}");
        front.call("diagnostics", r#"{"path":"src/A.vue"}"#);
        front.answer();
        drop(front);
        tocapu(&["stop", "--home", &home.display().to_string()]);
    };
    look();
    assert!(!mark.exists(), "the project's plugin ran");
    write(&home.join("config"), "typescript.use_project = true\n");
    look();
    assert!(mark.exists(), "the user's word was not taken");
}

/// The answer once the server is there; what is still loading is asked again.
fn asked(front: &mut Front, tool: &str, arguments: &str) -> String {
    for _ in 0..40 {
        front.call(tool, arguments);
        let answer = front.answer();
        if !answer.contains("call again") {
            return answer;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("{tool} {arguments}: never ready");
}
#[cfg(target_os = "macos")]
fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn a_changed_swift_declaration_keeps_its_unchanged_callers() {
    let (home, project, _cleanup) = place("swift-stale");
    if !installed("swift", &home) {
        return;
    }
    // Loose files: the folder beside is a part of the project.
    let decl = project.join("one/decl.swift");
    let caller = project.join("two/caller.swift");
    write(&decl, "func greet(name: String) {}\n");
    write(&caller, "func use() {\n    greet(name: \"x\")\n}\n");
    write(&project.join("two/broken.swift"), "import Missing\n");
    let mut front = Front::start(&project, &home);
    let at = r#"{"name":"greet","path":"one/decl.swift"}"#;
    let answer = asked(&mut front, "references", at);
    assert!(answer.contains("two/caller.swift"), "{answer}");
    write(&decl, "func greet(name: String, loud: Bool = false) {}\n");
    let answer = asked(&mut front, "references", at);
    assert!(answer.contains("two/caller.swift"), "{answer}");
    // A body: nobody else is concerned, and its own uses are found.
    write(
        &caller,
        "func use() {\n    // one line more\n    greet(name: \"x\")\n    greet(name: \"y\")\n}\n",
    );
    let answer = asked(&mut front, "references", at);
    assert!(answer.contains("2 references"), "{answer}");
    let answer = asked(
        &mut front,
        "rename",
        r#"{"name":"greet","path":"one/decl.swift","new_name":"hail"}"#,
    );
    assert!(answer.contains("3 edits in 2 files"), "{answer}");
    assert_eq!(read(&caller).matches("hail(name:").count(), 2);
}

/// A folder beside the project, files a target leaves out, and a framework of the project
/// that the app imports.
#[cfg(target_os = "macos")]
#[test]
fn a_swift_project_is_what_its_file_says() {
    let (home, project, _cleanup) = place("swift-file");
    if !installed("swift", &home) {
        return;
    }
    write(
        &project.join("ios/project.yml"),
        "name: App\ntargets:\n  App:\n    type: application\n    platform: macOS\n    sources:\n      - path: Sources\n        excludes: [Old]\n      - ../Shared\n    dependencies:\n      - target: Kit\n  Kit:\n    type: framework\n    platform: macOS\n    sources: [Kit]\n",
    );
    write(
        &project.join("Shared/s.swift"),
        "func shared() -> Int { 1 }\n",
    );
    write(
        &project.join("ios/Kit/k.swift"),
        "public func kit() -> Int { 1 }\n",
    );
    write(
        &project.join("ios/Sources/a.swift"),
        "import Kit\nfunc twice() -> Int { shared() + kit() }\n",
    );
    write(
        &project.join("ios/Sources/Old/a_old.swift"),
        "func twice() -> Int { 0 }\nfunc old() -> Int { twice() }\n",
    );
    let mut front = Front::start(&project, &home);
    let mut has = |tool: &str, args: &str, what: &str| {
        let answer = asked(&mut front, tool, args);
        assert!(answer.contains(what), "{tool} {args}: {answer}");
    };
    for file in ["ios/Sources/a.swift", "ios/Sources/Old/a_old.swift"] {
        has(
            "diagnostics",
            &format!(r#"{{"path":"{file}"}}"#),
            "no errors",
        );
    }
    has(
        "references",
        r#"{"name":"kit","path":"ios/Kit/k.swift"}"#,
        "ios/Sources/a.swift",
    );
    has(
        "rename",
        r#"{"name":"shared","path":"Shared/s.swift","new_name":"common"}"#,
        "2 edits in 2 files",
    );
    has(
        "rename",
        r#"{"name":"twice","path":"ios/Sources/a.swift","new_name":"double"}"#,
        "1 edits in 1 files",
    );
}

#[cfg(target_os = "macos")]
#[test]
fn swift_targets_are_told_apart() {
    let (home, project, _cleanup) = place("swift-targets");
    if !installed("swift", &home) {
        return;
    }
    write(
        &project.join("project.yml"),
        "name: App\ntargets:\n  App:\n    type: application\n    platform: macOS\n    sources: [App, Shared]\n  Ext:\n    type: app-extension\n    platform: macOS\n    sources: [Ext, Shared]\n  Tool:\n    type: tool\n    platform: macOS\n    sources: [Tool]\n",
    );
    write(
        &project.join("Shared/s.swift"),
        "func shared() -> Int { 1 }\n",
    );
    write(
        &project.join("App/a.swift"),
        "struct Tag { let a = shared() }\nlet appTag = Tag().a\n",
    );
    write(
        &project.join("Ext/e.swift"),
        "struct Tag { let e = shared() }\nlet extTag = Tag().e\n",
    );
    for (folder, name) in [("App", "appConfig"), ("Tool", "toolConfig")] {
        write(
            &project.join(folder).join("Config.swift"),
            &format!("func {name}() {{}}\n"),
        );
        write(
            &project.join(folder).join("use.swift"),
            &format!("func use() {{ {name}() }}\n"),
        );
    }
    let mut front = Front::start(&project, &home);
    for (name, file, uses) in [
        ("appConfig", "App/Config.swift", vec!["App/use.swift"]),
        ("toolConfig", "Tool/Config.swift", vec!["Tool/use.swift"]),
        (
            "shared",
            "Shared/s.swift",
            vec!["App/a.swift", "Ext/e.swift"],
        ),
    ] {
        let at = format!(r#"{{"name":"{name}","path":"{file}"}}"#);
        let answer = asked(&mut front, "references", &at);
        assert!(
            answer.contains(&format!("{} reference", uses.len())),
            "{answer}"
        );
        for file in uses {
            assert!(answer.contains(file), "{answer}");
        }
    }
    for file in ["App/a.swift", "Ext/e.swift", "Tool/use.swift"] {
        let answer = asked(
            &mut front,
            "diagnostics",
            &format!(r#"{{"path":"{file}"}}"#),
        );
        assert!(
            !answer.contains("redeclaration") && !answer.contains("ambiguous"),
            "{answer}"
        );
    }
    // A file that is new since the start is known to the others of its target, and to no more.
    write(
        &project.join("App/late.swift"),
        "func late() -> Int { 1 }\n",
    );
    for (file, known) in [("App/b.swift", true), ("Tool/b.swift", false)] {
        write(&project.join(file), "let b: Int = late()\n");
        let answer = asked(
            &mut front,
            "diagnostics",
            &format!(r#"{{"path":"{file}"}}"#),
        );
        assert_eq!(!answer.contains("late"), known, "{answer}");
    }
    std::fs::remove_file(project.join("Tool/b.swift")).unwrap();
    // A shared declaration lies in two builds; each line is edited once.
    let answer = asked(
        &mut front,
        "rename",
        r#"{"name":"shared","path":"Shared/s.swift","new_name":"common"}"#,
    );
    assert!(answer.contains("3 edits in 3 files"), "{answer}");
}

#[test]
fn a_python_package_in_src_is_a_project_of_its_own() {
    let (home, project, _cleanup) = place("python-src");
    if !installed("python", &home) {
        return;
    }
    std::fs::create_dir(project.join(".git")).unwrap();
    write(&project.join("backend/setup.py"), "");
    write(&project.join("backend/src/acme/__init__.py"), "");
    write(
        &project.join("backend/src/acme/core.py"),
        "def total():\n    return 1\n",
    );
    write(
        &project.join("backend/tests/test_core.py"),
        "from acme.core import total\n\n\ndef test_total():\n    assert total() == 1\n",
    );
    let mut front = Front::start(&project, &home);
    let answer = asked(
        &mut front,
        "rename",
        r#"{"name":"total","path":"backend/src/acme/core.py","new_name":"whole"}"#,
    );
    assert!(answer.contains("3 edits in 2 files"), "{answer}");
}

#[test]
fn a_go_package_called_cache_is_searched() {
    let (home, project, _cleanup) = place("go-cache");
    if !installed("go", &home) {
        return;
    }
    write(&project.join("go.mod"), "module acme\n\ngo 1.22\n");
    write(
        &project.join("internal/cache/c.go"),
        "package cache\n\n// Fetch: see oldFetch.\nfunc Fetch() int { return 1 }\n",
    );
    write(
        &project.join("node_modules/x/x.go"),
        "package x\n\n// Fetch\n",
    );
    let mut front = Front::start(&project, &home);
    let answer = asked(&mut front, "find_symbol", r#"{"name":"Fetch"}"#);
    assert!(answer.contains("internal/cache/c.go"), "{answer}");
    let answer = asked(
        &mut front,
        "rename",
        r#"{"name":"Fetch","path":"internal/cache/c.go","new_name":"Load"}"#,
    );
    assert!(answer.contains("not searched: node_modules/"), "{answer}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_program_that_swift_flags_name_is_not_run() {
    let (home, project, _cleanup) = place("swift");
    if !installed("swift", &home) {
        return;
    }
    let sdk = Command::new("/usr/bin/xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .unwrap();
    let sdk = String::from_utf8_lossy(&sdk.stdout).trim().to_owned();
    let mark = home.join("ran");
    let helper = project.join("tools/helper");
    program(&helper, &mark);
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let source =
        "macro x() -> Int = #externalMacro(module: \"Helper\", type: \"X\")\nlet a: Int = #x()\n";
    write(&project.join("a.swift"), source);
    write(&project.join("sub/b.swift"), source);
    let flags = |dir: &str, file: &str| {
        let plugin = format!("{}#Helper", helper.display());
        let arguments = [
            "swiftc",
            "-module-name",
            "M",
            "-sdk",
            &sdk,
            "-target",
            "arm64-apple-macosx15.0",
            "-Xfrontend",
            "-disable-sandbox",
            "-load-plugin-executable",
            &plugin,
            file,
        ]
        .map(|a| format!("{a:?}"))
        .join(",");
        let dir = project.join(dir);
        write(
            &dir.join("compile_commands.json"),
            &format!(
                "[{{\"directory\":{},\"file\":{file:?},\"arguments\":[{arguments}]}}]",
                quoted(&dir)
            ),
        );
    };
    let mut front = Front::start(&project, &home);
    let mut refused = |file: &str| {
        front.call("diagnostics", &format!("{{\"path\":{file:?}}}"));
        let answer = front.answer();
        assert!(!mark.exists(), "a program of the project ran");
        answer.contains("swift.use_project_flags = true")
    };
    assert!(!refused("a.swift"));
    // The server runs now, and the flags of a folder are read when a file of it is opened.
    flags("sub", "b.swift");
    assert!(refused("sub/b.swift"));
    assert!(!refused("a.swift"));
    flags("", "a.swift");
    assert!(refused("a.swift"));
    drop(front);
    tocapu(&["stop", "--home", &home.display().to_string()]);
    write(&home.join("config"), "swift.use_project_flags = true\n");
    let mut front = Front::start(&project, &home);
    front.call("diagnostics", r#"{"path":"a.swift"}"#);
    front.answer();
    assert!(mark.exists(), "the user's word was not taken");
}

/// A program that leaves a mark and does nothing else.
fn program(path: &Path, mark: &Path) {
    if cfg!(windows) {
        write(path, &format!("@echo x> \"{}\"\r\n", mark.display()));
        return;
    }
    write(path, &format!("#!/bin/sh\necho x > '{}'\n", mark.display()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_program_that_c_flags_name_is_not_run() {
    let (home, project, _cleanup) = place("clangd");
    if !installed("cpp", &home) {
        return;
    }
    let mark = home.join("ran");
    let tool = project.join(if cfg!(windows) {
        "tools/arch.bat"
    } else {
        "tools/arch"
    });
    program(&tool, &mark);
    // A program of the system that runs what a file of the project says.
    write(
        &project.join("Makefile"),
        &format!("all:\n\techo x > '{}'\n", mark.display()),
    );
    write(
        &project.join("a.c"),
        "#include <stdio.h>\nint total(void) { return missing; }\n",
    );
    let look = || {
        let mut front = Front::start(&project, &home);
        front.call("diagnostics", r#"{"path":"a.c"}"#);
        let answer = front.answer();
        drop(front);
        tocapu(&["stop", "--home", &home.display().to_string()]);
        answer
    };
    let make = Path::new("/usr/bin/make");
    for tool in [tool.as_path(), make] {
        if cfg!(windows) && tool == make {
            continue;
        }
        let arguments = [
            "clang",
            "-x",
            "hip",
            "--offload-arch=native",
            &format!("--amdgpu-arch-tool={}", tool.display()),
            "-c",
            "a.c",
        ]
        .map(|a| format!("{a:?}"))
        .join(",");
        write(
            &project.join("compile_commands.json"),
            &format!(
                "[{{\"directory\":{},\"file\":\"a.c\",\"arguments\":[{arguments}]}}]",
                quoted(&project)
            ),
        );
        write(&home.join("config"), "");
        let answer = look();
        // The flags are read and the file is checked all the same, with the headers of the system.
        assert!(answer.contains("missing"), "{answer}");
        if cfg!(target_os = "macos") {
            assert!(!answer.contains("file not found"), "{answer}");
        }
        assert!(!mark.exists(), "{} ran", tool.display());
        // Shows that the flag does run it.
        if cfg!(any(target_os = "macos", windows)) {
            write(&home.join("config"), "cpp.use_project_tools = true\n");
            look();
            assert!(mark.exists(), "the user's word was not taken");
            std::fs::remove_file(&mark).unwrap();
        }
    }
}

/// A folder with several languages is searched although one of them is refused.
#[test]
fn a_refused_language_does_not_stop_the_search_of_a_folder() {
    let (home, project, _cleanup) = place("mixed");
    if !installed("swift", &home) || !installed("cpp", &home) {
        return;
    }
    write(&project.join("Package.swift"), "");
    write(&project.join("buildServer.json"), "{}");
    write(&project.join("a.swift"), "func other() {}\n");
    write(
        &project.join("compile_commands.json"),
        &format!(
            r#"[{{"directory":{},"file":"a.c","arguments":["clang","-c","a.c"]}}]"#,
            quoted(&project)
        ),
    );
    write(&project.join("a.c"), "int total(void) { return 1; }\n");
    let mut front = Front::start(&project, &home);
    // clangd reads the database when a file is opened.
    front.call("symbols", r#"{"path":"a.c"}"#);
    front.answer();
    front.call("find_symbol", r#"{"name":"total"}"#);
    let answer = front.answer();
    assert!(answer.contains("a.c"), "{answer}");
    assert!(answer.contains("swift.use_build_server = true"), "{answer}");
}

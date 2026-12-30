//! Answers for a Python interpreter, so that none of the project is started.
//!
//! basedpyright learns the search path and the version by running the `python` of the project's `.venv`,
//! which is a program from the project. Both can be read from the files of the environment. So the server
//! is given this program as its interpreter: it runs `tocapu -c <code>` and gets the same answer. In a
//! project without a `.venv` the `python3` of the user's PATH answers, as it would without this; only that
//! Windows does not get to look for it in the project, its current directory.
use crate::json::{self, Value};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Names the project's environment, which need not exist.
pub const ENV: &str = "TOCAPU_PYTHON_ENV";

/// Acts as `python <args>`.
pub fn run(dir: &Path, args: &[OsString]) -> i32 {
    // The test by which basedpyright takes an environment by itself (`service.ts` in its 1.40).
    let program = dir.join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    });
    if program.exists() {
        let code = args.last().map(|code| code.to_string_lossy());
        // `-I` leaves the environment out, as in Python.
        let own = (!args.iter().any(|arg| arg == "-I"))
            .then(|| std::env::var_os("PYTHONPATH"))
            .flatten()
            .unwrap_or_default();
        return match code.and_then(|code| answer(dir, &code, &own)) {
            Some(answer) => {
                print!("{answer}");
                0
            }
            None => 1,
        };
    }
    let Some(python) = crate::lang::python() else {
        return 1;
    };
    let mut command = std::process::Command::new(python);
    crate::lang::no_window(command.args(args));
    command.status().ok().and_then(|s| s.code()).unwrap_or(1)
}

/// The answer to basedpyright's code (`fullAccessHost.ts`), or nothing for code that is not known here.
fn answer(dir: &Path, code: &str, own: &OsStr) -> Option<String> {
    let config = std::fs::read_to_string(dir.join("pyvenv.cfg")).unwrap_or_default();
    let libs = libraries(dir);
    let version = version(&config).or_else(|| {
        let name = libs.first()?.parent()?.file_name()?.to_str()?;
        numbers(name.trim_start_matches(|c: char| !c.is_ascii_digit()))
    })?;
    let text = |path: &Path| Value::Str(path.to_string_lossy().into_owned());
    let value = if code.contains("sys.version_info") {
        let part = |i: usize| Value::Num(version.get(i).copied().unwrap_or(0) as f64);
        Value::Arr(vec![
            part(0),
            part(1),
            part(2),
            Value::Str("final".into()),
            Value::Num(0.0),
        ])
    } else if code.contains("sys.prefix") {
        let name = format!("python{}.{}", version[0], version.get(1).unwrap_or(&0));
        let base = base(&config, &name);
        let mut paths = Vec::new();
        for standard in [base.as_deref(), Some(dir)].into_iter().flatten() {
            let lib = if cfg!(windows) {
                standard.join("Lib")
            } else {
                standard.join("lib").join(&name)
            };
            if lib.join("os.py").is_file() {
                paths.push(lib.join("lib-dynload"));
                paths.insert(0, lib);
                break;
            }
        }
        let shared = setting(&config, "include-system-site-packages") == Some("true");
        let mut site = matching(libs, &name);
        if shared {
            // Homebrew keeps the packages of all its Pythons in a folder further up. ponytail: the
            // user's own folder (`pip install --user`) is left out; `python.use_project` finds it.
            let home = setting(&config, "home").map(Path::new);
            let above = home.into_iter().flat_map(Path::ancestors).skip(1).take(3);
            for folder in base.as_deref().into_iter().chain(above) {
                site.extend(matching(libraries(folder), &name));
            }
        }
        for folder in site {
            let linked = path_files(&folder);
            paths.push(folder);
            paths.extend(linked);
        }
        // PYTHONPATH goes first; there an entry can be relative, or empty for the current directory.
        if !own.is_empty() {
            let here = std::env::current_dir().ok()?;
            let absolute = |path: PathBuf| match path.as_os_str().is_empty() {
                true => here.clone(),
                false => here.join(path),
            };
            let own = std::env::split_paths(own).map(absolute);
            paths = own.chain(paths).collect();
        }
        paths.retain(|path| path.exists());
        let mut seen = std::collections::HashSet::new();
        paths.retain(|path| seen.insert(path.clone()));
        Value::Obj(vec![
            (
                "path".into(),
                Value::Arr(paths.iter().map(|p| text(p)).collect()),
            ),
            ("prefix".into(), text(dir)),
        ])
    } else {
        return None;
    };
    Some(json::to_string(&value))
}

fn setting<'a>(config: &'a str, key: &str) -> Option<&'a str> {
    config
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(k, v)| k.trim().eq_ignore_ascii_case(key).then(|| v.trim()))
}
/// `3.13.1` of `3.13.1`, `3.13.1.final.0` and `3.13.1rc1`.
fn numbers(text: &str) -> Option<Vec<u32>> {
    let parts: Vec<u32> = text
        .split('.')
        .map_while(|part| {
            let end = part
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(part.len());
            part[..end].parse().ok()
        })
        .take(3)
        .collect();
    (parts.len() >= 2).then_some(parts)
}
/// venv writes `version`, virtualenv and uv `version_info`.
fn version(config: &str) -> Option<Vec<u32>> {
    ["version", "version_info"]
        .iter()
        .find_map(|key| numbers(setting(config, key)?))
}
/// The folder of the Python that the environment was made from.
fn base(config: &str, name: &str) -> Option<PathBuf> {
    let home = PathBuf::from(setting(config, "home")?);
    if cfg!(windows) {
        return Some(home);
    }
    // The program is often a link into the real folder.
    let program = [name, "python3", "python"]
        .iter()
        .find_map(|program| std::fs::canonicalize(home.join(program)).ok())?;
    Some(program.parent()?.parent()?.to_path_buf())
}
/// The folders of installed packages below a Python or an environment.
fn libraries(dir: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        return vec![dir.join("Lib/site-packages")];
    }
    let mut found: Vec<_> = ["lib", "lib64"]
        .iter()
        .filter_map(|lib| std::fs::read_dir(dir.join(lib)).ok())
        .flat_map(|entries| entries.flatten())
        .flat_map(|entry| ["site-packages", "dist-packages"].map(|name| entry.path().join(name)))
        .filter(|path| path.is_dir())
        .collect();
    found.sort();
    found
}
/// `lib64` is often a link to `lib`; of several versions only the right one counts.
fn matching(folders: Vec<PathBuf>, name: &str) -> Vec<PathBuf> {
    let right = |path: &PathBuf| {
        path.parent()
            .and_then(Path::file_name)
            .is_some_and(|folder| folder == name || folder == "python3")
    };
    let any = folders.iter().any(right);
    let mut seen = std::collections::HashSet::new();
    folders
        .into_iter()
        .filter(|path| !any || right(path))
        .filter(|path| seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone())))
        .collect()
}
/// The folders that `.pth` files add. Their `import` lines are code and are left out.
fn path_files(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "pth") && path.is_file())
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .flat_map(|text| {
            text.lines()
                .map(str::trim_end)
                .filter(|line| {
                    !line.is_empty()
                        && !line.starts_with('#')
                        && !line.starts_with("import ")
                        && !line.starts_with("import\t")
                })
                .map(|line| folder.join(line))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether a folder has a file that a project may have, and a tool folder inside a
/// repository as well.
pub fn has_requirements(dir: &Path) -> bool {
    ["setup.py", "setup.cfg", "requirements.txt"]
        .iter()
        .any(|m| dir.join(m).is_file())
}

/// Whether a folder with setup.py, setup.cfg or requirements.txt can be a project of its
/// own: it has its own environment (`.venv`), or a `src/`, which only a server started in
/// that folder puts on its search path.
pub fn own_project(dir: &Path) -> bool {
    has_requirements(dir) && (dir.join("src").is_dir() || dir.join(".venv/pyvenv.cfg").is_file())
}

/// Whether a Python file below `outer` imports `inner`, a folder below it, by its path from
/// `outer` (`from lib.core import x` for `lib/`). Then a server started in `inner` would not
/// see that use. An import counts only if what it names is there: `import lib.core` in a
/// project `lib/` with `lib/src/lib/core.py` means the installed package.
///
/// Asked with every call, so the answer is kept: a file found is looked at again, and that
/// there is none holds for 20 times as long as the search took.
pub fn imported_from(outer: &Path, inner: &Path) -> bool {
    type Known = HashMap<(PathBuf, PathBuf), (Instant, Duration, Option<PathBuf>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let key = (outer.to_path_buf(), inner.to_path_buf());
    let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let before = known().as_ref().and_then(|k| k.get(&key).cloned());
    match before {
        Some((_, _, Some(file))) if imports_folder(outer, inner, &file) => return true,
        Some((at, took, None)) if at.elapsed() < took * 20 => return false,
        _ => {}
    }
    let start = Instant::now();
    let found = importer(outer, inner);
    let answer = found.is_some();
    known()
        .get_or_insert_default()
        .insert(key, (Instant::now(), start.elapsed(), found));
    answer
}

/// The first file found that imports `inner`; none is found after `SEARCH`.
fn importer(outer: &Path, inner: &Path) -> Option<PathBuf> {
    const SEARCH: Duration = Duration::from_secs(20);
    let end = Instant::now() + SEARCH;
    let mut folders = vec![outer.to_path_buf()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if Instant::now() >= end {
                return None;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !crate::tools::skipped_dir(&path) {
                    folders.push(path);
                }
            } else if kind.is_file()
                && path.extension().is_some_and(|e| e == "py" || e == "pyi")
                && imports_folder(outer, inner, &path)
            {
                return Some(path);
            }
        }
    }
    None
}

fn imports_folder(outer: &Path, inner: &Path, file: &Path) -> bool {
    let Some(folder) = inner
        .strip_prefix(outer)
        .ok()
        .and_then(|p| p.to_str())
        .map(|p| p.replace(['/', '\\'], "."))
        .filter(|p| !p.is_empty())
    else {
        return false;
    };
    let Ok(text) = crate::tools::project_text(outer, file) else {
        return false;
    };
    let last = folder.rsplit('.').next().unwrap_or(&folder);
    text.contains(last)
        && imports(&text).iter().any(|(module, name)| {
            let whole = match name {
                Some(name) => format!("{module}.{name}"),
                None => module.to_string(),
            };
            if whole == folder {
                return name.is_some() || inner.join("__init__.py").is_file();
            }
            let there = |module: &str| {
                module.strip_prefix(&folder).is_some_and(|rest| {
                    rest.strip_prefix('.').is_some_and(|rest| {
                        let path = inner.join(rest.replace('.', "/"));
                        path.is_dir()
                            || ["py", "pyi"].iter().any(|e| {
                                let mut file = path.clone().into_os_string();
                                file.push(format!(".{e}"));
                                Path::new(&file).is_file()
                            })
                    })
                })
            };
            there(&whole)
                || there(module)
                || **module == *folder && inner.join("__init__.py").is_file()
        })
}

/// The absolute imports of a Python text: a module, and for `from module import name` the
/// name. Read by lines; what stands in a string that looks like an import counts too.
fn imports(text: &str) -> Vec<(Rc<str>, Option<String>)> {
    let mut out = Vec::new();
    let mut lines = text.lines();
    let word = |text: &str| {
        let text = text.trim().trim_matches(['(', ')', '\\']).trim();
        text.split_whitespace().next().unwrap_or("").to_owned()
    };
    let code = |line: &str| line.split('#').next().unwrap_or("").to_owned();
    while let Some(line) = lines.next() {
        // `import a; import b` and `if x: import a` are rare and not worth a parser.
        let line = code(line.trim_start());
        if let Some(rest) = line.strip_prefix("import ") {
            out.extend(rest.split(',').map(|m| (word(m).into(), None)));
        } else if let Some((module, names)) = line
            .strip_prefix("from ")
            .and_then(|rest| rest.split_once(" import"))
        {
            let module = module.trim();
            // Relative, or longer than a path can be.
            if module.starts_with('.') || module.len() > 4096 {
                continue;
            }
            let module: Rc<str> = module.into();
            let mut names = names.to_owned();
            let goes_on = |line: &str| line.trim_end().ends_with('\\');
            let mut open = names.trim_start().starts_with('(') && !names.contains(')');
            let mut joined = goes_on(&names);
            // Only the line that is added is looked at: a list may have any number of them.
            while open || joined {
                let Some(next) = lines.next() else {
                    break;
                };
                let next = code(next);
                if joined {
                    names.truncate(names.trim_end().trim_end_matches('\\').len());
                }
                names.push(' ');
                names.push_str(&next);
                open &= !next.contains(')');
                joined = goes_on(&next);
            }
            out.extend(
                names
                    .split(',')
                    .map(|n| (module.clone(), Some(word(n))))
                    .filter(|(_, n)| n.as_ref().is_some_and(|n| !n.is_empty())),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    const PATHS: &str =
        "import sys, json; json.dump(dict(path=orig_sys_path, prefix=sys.prefix), sys.stdout)";
    const VERSION: &str = "import sys, json; json.dump(tuple(sys.version_info), sys.stdout)";

    #[test]
    fn an_environment_is_read_not_run() {
        let dir = std::env::temp_dir().join(format!("tocapu-python-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let venv = dir.join("project/.venv");
        let (site, base_lib) = if cfg!(windows) {
            (venv.join("Lib/site-packages"), dir.join("base/Lib"))
        } else {
            (
                venv.join("lib/python3.12/site-packages"),
                dir.join("base/lib/python3.12"),
            )
        };
        let home = if cfg!(windows) {
            dir.join("base")
        } else {
            dir.join("base/bin")
        };
        for folder in [&site, &base_lib.join("site-packages"), &home] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::create_dir_all(dir.join("linked")).unwrap();
        std::fs::write(home.join("python3"), "").unwrap();
        std::fs::write(base_lib.join("os.py"), "").unwrap();
        std::fs::write(
            site.join("a.pth"),
            format!(
                "# a comment\nimport evil\n{}\nmissing\n",
                dir.join("linked").display()
            ),
        )
        .unwrap();
        let config = |extra: &str| {
            std::fs::write(
                venv.join("pyvenv.cfg"),
                format!("home = {}\n{extra}", home.display()),
            )
            .unwrap();
        };
        let none = OsStr::new("");
        let paths = || {
            let value = json::parse(&answer(&venv, PATHS, none).unwrap()).unwrap();
            assert_eq!(value.str_at("prefix"), Some(&*venv.to_string_lossy()));
            value
                .get("path")
                .and_then(Value::as_array)
                .unwrap()
                .iter()
                .map(|p| std::fs::canonicalize(p.as_str().unwrap()).unwrap())
                .collect::<Vec<_>>()
        };
        let real = |p: &Path| std::fs::canonicalize(p).unwrap();
        config("version = 3.12.4\n");
        assert_eq!(
            answer(&venv, VERSION, none).as_deref(),
            Some(r#"[3,12,4,"final",0]"#)
        );
        assert_eq!(
            paths(),
            [real(&base_lib), real(&site), real(&dir.join("linked"))]
        );
        config("version_info = 3.12.4.final.0\ninclude-system-site-packages = true\n");
        assert_eq!(
            answer(&venv, VERSION, none).as_deref(),
            Some(r#"[3,12,4,"final",0]"#)
        );
        assert_eq!(paths().last(), Some(&real(&base_lib.join("site-packages"))));
        // Without a word on the version the folder name tells it; Windows has none there.
        config("");
        let version = answer(&venv, VERSION, none);
        assert_eq!(
            version.as_deref(),
            (!cfg!(windows)).then_some(r#"[3,12,0,"final",0]"#)
        );
        config("version = 3.12.4\n");
        assert_eq!(answer(&venv, "print(1)", none), None);
        let own = std::env::join_paths([Path::new("src"), &home]).unwrap();
        let text = answer(&venv, PATHS, &own).unwrap();
        let value = json::parse(&text).unwrap();
        let paths = value.get("path").and_then(Value::as_array).unwrap();
        let here = std::env::current_dir().unwrap().join("src");
        for (path, right) in paths.iter().zip([&here, &home]) {
            assert_eq!(path.as_str(), Some(&*right.to_string_lossy()));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn long_import_lists_are_read_in_one_go() {
        let names = |text: &str| -> Vec<String> {
            imports(text)
                .into_iter()
                .map(|(module, name)| format!("{module}:{}", name.unwrap_or_default()))
                .collect()
        };
        assert_eq!(
            names(
                "from a.b import (x, # one\n  y as z,\n\n  w)\nfrom c import d, \\\n  e\nimport f\n"
            ),
            ["a.b:x", "a.b:y", "a.b:w", "c:d", "c:e", "f:"]
        );
        let mut text = format!("from {} import (\n", "m".repeat(4000));
        text.push_str(&"a,\n".repeat(300_000));
        let start = Instant::now();
        assert_eq!(imports(&text).len(), 300_000);
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(imports(&format!("from {} import x\n", "m".repeat(5000))).is_empty());
    }
}

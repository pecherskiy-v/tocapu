use crate::{daemon, json, lang};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const AGENTS: [&str; 4] = ["claude", "codex", "opencode", "vibe"];

fn path(home: &Path, agent: &str) -> PathBuf {
    match agent {
        "claude" => home.join(".claude.json"),
        "codex" => home.join(".codex/config.toml"),
        "vibe" => home.join(".vibe/config.toml"),
        _ => {
            let dir = home.join(".config/opencode");
            let jsonc = dir.join("opencode.jsonc");
            if jsonc.exists() {
                jsonc
            } else {
                dir.join("opencode.json")
            }
        }
    }
}
fn installed(home: &Path, agent: &str) -> bool {
    match agent {
        "claude" => home.join(".claude.json").exists() || home.join(".claude").is_dir(),
        "codex" => home.join(".codex").is_dir(),
        "opencode" => home.join(".config/opencode").is_dir(),
        _ => home.join(".vibe").is_dir(),
    }
}
fn quoted(s: &str) -> String {
    json::to_string(&json::Value::Str(s.into()))
}
fn binary() -> Result<String, String> {
    let p = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())?;
    let s = p.to_str().ok_or("binary path is not UTF-8")?;
    Ok(s.strip_prefix(r"\\?\UNC\")
        .map(|x| format!(r"\\{x}"))
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(s).to_string()))
}

// Return the byte spans of members in an already validated JSON object.
fn members(text: &str, start: usize) -> Result<Vec<(String, usize, usize, usize)>, String> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let mut out = Vec::new();
    loop {
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        if bytes.get(i) == Some(&b'}') {
            break;
        }
        let key_start = i;
        i = string_end(bytes, i)?;
        let key = json::parse(&text[key_start..i])
            .map_err(|e| e.to_string())?
            .as_str()
            .ok_or("invalid key")?
            .to_string();
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        if bytes.get(i) != Some(&b':') {
            return Err("invalid object".into());
        }
        i += 1;
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        let value = i;
        i = value_end(bytes, i)?;
        out.push((key, key_start, value, i));
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        if bytes.get(i) == Some(&b',') {
            i += 1;
        } else if bytes.get(i) != Some(&b'}') {
            return Err("invalid object".into());
        }
    }
    Ok(out)
}
fn string_end(b: &[u8], mut i: usize) -> Result<usize, String> {
    if b.get(i) != Some(&b'"') {
        return Err("expected string".into());
    }
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Err("unterminated string".into())
}
fn value_end(b: &[u8], i: usize) -> Result<usize, String> {
    if b.get(i) == Some(&b'"') {
        return string_end(b, i);
    }
    if matches!(b.get(i), Some(b'{' | b'[')) {
        let mut stack = Vec::new();
        let mut p = i;
        while p < b.len() {
            match b[p] {
                b'"' => {
                    p = string_end(b, p)?;
                    continue;
                }
                b'{' | b'[' => stack.push(b[p]),
                b'}' | b']' => {
                    stack.pop();
                    if stack.is_empty() {
                        return Ok(p + 1);
                    }
                }
                _ => (),
            }
            p += 1;
        }
        return Err("unterminated value".into());
    }
    let mut p = i;
    while p < b.len() && !matches!(b[p], b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t') {
        p += 1;
    }
    Ok(p)
}
/// Adds `member` to the object that starts at `start`: after its last member, on a line of its own with
/// the same indent, so that removing it again gives back the original bytes.
fn append(
    source: &str,
    start: usize,
    list: &[(String, usize, usize, usize)],
    member: &str,
) -> String {
    let Some((_, begin, _, end)) = list.last() else {
        return format!("{}{member}{}", &source[..start + 1], &source[start + 1..]);
    };
    let line = source[..*begin].rfind('\n').map_or(0, |i| i + 1);
    let indent = &source[line..*begin];
    let gap = if indent.trim().is_empty() && line > 0 {
        format!("\n{indent}")
    } else {
        " ".into()
    };
    format!("{},{gap}{member}{}", &source[..*end], &source[*end..])
}
fn json_edit(text: &str, keys: &[&str], entry: Option<&str>) -> Result<String, String> {
    let source = if text.trim().is_empty() { "{}" } else { text };
    json::parse(source).map_err(|e| format!("invalid JSON (comments are not supported): {e}"))?;
    let mut start = source.len() - source.trim_start().len();
    for (index, key) in keys[..keys.len() - 1].iter().enumerate() {
        if source.as_bytes().get(start) != Some(&b'{') {
            return Err(format!("{key} parent is not an object"));
        }
        let list = members(source, start)?;
        if let Some((_, _, v, _)) = list.iter().find(|m| m.0 == *key) {
            start = *v;
        } else {
            if entry.is_none() {
                return Ok(source.to_string());
            }
            let mut value = entry.unwrap().to_string();
            for k in keys[index..].iter().rev() {
                value = format!("{{{}:{value}}}", quoted(k));
            }
            return Ok(append(source, start, &list, &value[1..value.len() - 1]));
        }
    }
    if source.as_bytes().get(start) != Some(&b'{') {
        return Err("server container is not an object".into());
    }
    let list = members(source, start)?;
    let pos = list.iter().position(|m| m.0 == keys[keys.len() - 1]);
    match (pos, entry) {
        (Some(i), Some(value)) => {
            let (_, _, v, end) = &list[i];
            Ok(format!("{}{value}{}", &source[..*v], &source[*end..]))
        }
        (Some(_), None) if list.len() == 1 && keys.len() > 1 => {
            // The container held nothing else: take it away too, so an uninstall leaves no empty shell.
            json_edit(source, &keys[..keys.len() - 1], None)
        }
        (Some(i), None) => {
            let (_, begin, _, end) = list[i];
            let (a, b) = if i + 1 < list.len() {
                (begin, list[i + 1].1)
            } else if i > 0 {
                (list[i - 1].3, end)
            } else {
                (begin, end)
            };
            Ok(format!("{}{}", &source[..a], &source[b..]))
        }
        (None, Some(value)) => Ok(append(
            source,
            start,
            &list,
            &format!("{}: {value}", quoted(keys[keys.len() - 1])),
        )),
        (None, None) => Ok(source.to_string()),
    }
}
fn toml_code(line: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut escaped = false;
    for c in line.chars() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                out.push(if matches!(c, '[' | ']') { ' ' } else { c });
            }
            None if c == '#' => break,
            None => {
                if matches!(c, '\'' | '"') {
                    quote = Some(c);
                }
                out.push(c);
            }
        }
    }
    out
}
fn toml_span(s: &str, agent: &str) -> Option<(usize, usize)> {
    let mut heads = Vec::new();
    let mut at = 0;
    let mut depth = 0i32;
    for line in s.split_inclusive('\n') {
        let code = toml_code(line);
        if depth == 0 && code.trim_start().starts_with('[') {
            heads.push(at);
        } else {
            depth = (depth + code.matches('[').count() as i32 - code.matches(']').count() as i32)
                .max(0);
        }
        at += line.len();
    }
    heads.push(s.len());
    heads.windows(2).map(|w|(w[0],w[1])).find(|&(a,b)| { let table=&s[a..b]; let head=toml_code(table.lines().next().unwrap_or("")); if agent=="codex" { head.trim()=="[mcp_servers.tocapu]" } else { head.trim()=="[[mcp_servers]]" && table.lines().any(|l| matches!(toml_code(l).split_once('='), Some((k,v)) if k.trim()=="name" && matches!(v.trim(), "\"tocapu\"" | "'tocapu'"))) } })
}
fn toml_edit(s: &str, agent: &str, entry: Option<&str>) -> String {
    if let Some((a, b)) = toml_span(s, agent) {
        return format!("{}{}{}", &s[..a], entry.unwrap_or(""), &s[b..]);
    }
    match entry {
        Some(e) => format!(
            "{}{}{}",
            s,
            if s.is_empty() || s.ends_with('\n') {
                ""
            } else {
                "\n"
            },
            e
        ),
        None => s.to_string(),
    }
}
/// Replaces a file in one step. It keeps its permissions (these files can hold tokens), and a link
/// stays a link: the file it leads to is the one that changes.
pub fn write_file(path: &Path, data: &str) -> Result<(), String> {
    let target = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => crate::tools::canonical(path)
            .map_err(|e| format!("{} is a link that leads nowhere: {e}", path.display()))?,
        _ => path.to_path_buf(),
    };
    let path = target.as_path();
    fs::create_dir_all(path.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_extension(format!("tocapu-{}-{stamp}.tmp", std::process::id()));
    let written = crate::edit::create_private(&tmp).and_then(|mut file| {
        std::io::Write::write_all(&mut file, data.as_bytes())?;
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    #[cfg(windows)]
    if path.exists() {
        // Windows rename replaces an existing file through MoveFileExW.
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn MoveFileExW(a: *const u16, b: *const u16, flags: u32) -> i32;
        }
        let a: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let b: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 1) } == 0 {
            let e = std::io::Error::last_os_error();
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        return Ok(());
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}
fn backup(path: &Path, home: &Path, agent: &str) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let dir = home.join("backups");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let name = path.file_name().ok_or("no filename")?.to_string_lossy();
    let dest = dir.join(format!("{agent}-{t}-{name}"));
    if !dest.exists() {
        fs::copy(path, dest).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn change(
    user: &Path,
    home: &Path,
    explicit_home: bool,
    only: Option<&str>,
    install: bool,
) -> Result<(), String> {
    if only.is_some_and(|a| !AGENTS.contains(&a)) {
        return Err("unknown agent".into());
    }
    let exe = binary()?;
    let mut args = vec!["mcp".to_string()];
    if explicit_home {
        args.extend(["--home".into(), home.to_string_lossy().into_owned()]);
    }
    let array = format!(
        "[{}]",
        args.iter()
            .map(|s| quoted(s))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut error = false;
    for agent in AGENTS.into_iter().filter(|a| only.is_none_or(|x| x == *a)) {
        if !installed(user, agent) {
            println!("{agent}: not installed");
            continue;
        }
        let p = path(user, agent);
        let result = (|| -> Result<&str, String> {
            let old = match fs::read_to_string(&p) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.to_string()),
            };
            if !install && old.is_empty() {
                return Ok("no entry");
            }
            let value = match agent {
                "claude" => format!(
                    "{{\"type\":\"stdio\",\"command\":{},\"args\":{array}}}",
                    quoted(&exe)
                ),
                "opencode" => {
                    let mut command = vec![quoted(&exe)];
                    command.extend(args.iter().map(|s| quoted(s)));
                    format!(
                        // OpenCode's `mcp.servers` entries allow no `enabled` key (schema
                        // `Mcp.LocalConfigEncoded`, additionalProperties false); a server
                        // connects unless `disabled` is set.
                        "{{\"type\":\"local\",\"command\":[{}]}}",
                        command.join(", ")
                    )
                }
                "codex" => format!(
                    "[mcp_servers.tocapu]\ncommand = {}\nargs = {array}\nstartup_timeout_sec = 30\ntool_timeout_sec = 60\n",
                    quoted(&exe)
                ),
                _ => format!(
                    "[[mcp_servers]]\nname = \"tocapu\"\ntransport = \"stdio\"\ncommand = {}\nargs = {array}\n",
                    quoted(&exe)
                ),
            };
            let existed = if matches!(agent, "codex" | "vibe") {
                toml_span(&old, agent).is_some()
            } else {
                let keys: &[&str] = if agent == "claude" {
                    &["mcpServers", "tocapu"]
                } else {
                    &["mcp", "servers", "tocapu"]
                };
                let mut v = json::parse(if old.trim().is_empty() { "{}" } else { &old })
                    .map_err(|e| e.to_string())?;
                for key in keys {
                    v = v.get(key).cloned().unwrap_or(json::Value::Null);
                }
                v != json::Value::Null
            };
            let new = if matches!(agent, "codex" | "vibe") {
                toml_edit(&old, agent, install.then_some(value.as_str()))
            } else {
                json_edit(
                    &old,
                    if agent == "claude" {
                        &["mcpServers", "tocapu"]
                    } else {
                        &["mcp", "servers", "tocapu"]
                    },
                    install.then_some(value.as_str()),
                )?
            };
            if new != old {
                backup(&p, home, agent)?;
                write_file(&p, &new)?;
            }
            Ok(if install {
                if existed { "updated" } else { "added" }
            } else if existed {
                "removed"
            } else {
                "no entry"
            })
        })();
        match result {
            Ok(state) => println!("{agent}: {state} {}", p.display()),
            Err(e) => {
                eprintln!("{agent}: {e}");
                error = true;
            }
        }
    }
    if error { Err(String::new()) } else { Ok(()) }
}
fn agent_entry(user: &Path, agent: &str) -> Result<Option<String>, String> {
    let text = match fs::read_to_string(path(user, agent)) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if matches!(agent, "codex" | "vibe") {
        return Ok(toml_span(&text, agent).and_then(|(a, b)| {
            text[a..b].lines().find_map(|line| {
                let (k, v) = line.split_once('=')?;
                if k.trim() != "command" {
                    return None;
                }
                let v = v.trim();
                if v.starts_with('"') {
                    json::parse(v).ok()?.as_str().map(str::to_string)
                } else {
                    v.strip_prefix('\'')?.strip_suffix('\'').map(str::to_string)
                }
            })
        }));
    }
    let v = json::parse(&text).map_err(|e| e.to_string())?;
    let entry = if agent == "claude" {
        v.get("mcpServers").and_then(|v| v.get("tocapu"))
    } else {
        v.get("mcp")
            .and_then(|v| v.get("servers"))
            .and_then(|v| v.get("tocapu"))
    };
    Ok(entry
        .and_then(|v| {
            if agent == "claude" {
                v.str_at("command")
            } else {
                v.get("command")?.as_array()?.first()?.as_str()
            }
        })
        .map(str::to_string))
}
fn version(cmd: &lang::ServerCommand, language: lang::Lang) -> String {
    use std::process::{Command, Stdio};
    // npm packages: the version is in the package.json two levels above the server script.
    if matches!(
        language,
        lang::Lang::Vue | lang::Lang::Php | lang::Lang::Bash
    ) {
        return cmd
            .args
            .first()
            .and_then(|s| Path::new(s).parent()?.parent())
            .and_then(|p| std::fs::read_to_string(p.join("package.json")).ok())
            .and_then(|s| crate::json::parse(&s).ok())
            .and_then(|v| v.str_at("version").map(str::to_owned))
            .unwrap_or_else(|| "version unavailable".into());
    }
    if language == lang::Lang::Kotlin {
        return cmd
            .program
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("version unavailable")
            .into();
    }
    let mut command = Command::new(&cmd.program);
    if language == lang::Lang::Swift {
        let swift = cmd
            .program
            .with_file_name(if cfg!(windows) { "swift.exe" } else { "swift" });
        if !swift.is_file() {
            return "version unavailable".into();
        }
        command = Command::new(swift);
    }
    if language == lang::Lang::TypeScript
        && let Some(script) = cmd.args.first()
    {
        command.arg(script);
    }
    if language == lang::Lang::Python {
        // The language server has no --version; the checker next to it does.
        let name = cmd
            .program
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        command = Command::new(cmd.program.with_file_name(name.replace("-langserver", "")));
    }
    command
        .arg(if language == lang::Lang::Go {
            "version"
        } else {
            "--version"
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    lang::no_window(&mut command);
    let Ok(mut child) = command.spawn() else {
        return "version unavailable".into();
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                use std::io::Read;
                let mut s = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut s);
                }
                let line = s
                    .lines()
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("version unavailable")
                    .to_string();
                // `dart --version` adds a build stamp and the platform after the channel.
                return match language {
                    lang::Lang::Dart => line.split(" (").next().unwrap_or(&line).to_string(),
                    _ => line,
                };
            }
            Ok(None) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(25))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return "version unavailable".into();
            }
        }
    }
}
pub fn doctor(user: &Path, home: &Path, write: bool) -> Result<(), String> {
    let exe = binary()?;
    println!("binary: {exe} ({})", env!("CARGO_PKG_VERSION"));
    println!("home: {}", home.display());
    let _ = daemon::status(home);
    let root = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut found = Vec::new();
    for l in lang::Lang::ALL {
        match lang::locate(l, &root, &root, home) {
            Ok(cmd) => {
                println!(
                    "{}: {} ({})",
                    l.name(),
                    cmd.program.display(),
                    version(&cmd, l)
                );
                let key = match l {
                    lang::Lang::Rust => "rust_analyzer",
                    lang::Lang::Go => "gopls",
                    lang::Lang::TypeScript => "typescript_server",
                    lang::Lang::Vue => "vue_server",
                    lang::Lang::Python => "python_server",
                    lang::Lang::Cpp => "clangd",
                    lang::Lang::Kotlin => "kotlin_server",
                    lang::Lang::Swift => "sourcekit_lsp",
                    lang::Lang::Php => "php_server",
                    lang::Lang::Dart => "dart_server",
                    lang::Lang::Bash => "bash_server",
                };
                let p = if matches!(
                    l,
                    lang::Lang::TypeScript | lang::Lang::Vue | lang::Lang::Php
                ) {
                    PathBuf::from(cmd.args.first().unwrap())
                        .ancestors()
                        .find(|p| p.join("package.json").is_file())
                        .unwrap_or(Path::new(""))
                        .to_path_buf()
                } else {
                    cmd.program
                };
                found.push((key, p));
            }
            Err(e) => println!(
                "{}: missing: {}",
                l.name(),
                e.split("Install it with: ").nth(1).unwrap_or(&e)
            ),
        }
    }
    for agent in AGENTS {
        if !installed(user, agent) {
            println!("{agent}: not installed");
            continue;
        }
        match agent_entry(user, agent) {
            Ok(None) => println!("{agent}: no entry"),
            Ok(Some(p)) if p.eq_ignore_ascii_case(&exe) => {
                println!("{agent}: entry points at this binary")
            }
            Ok(Some(p)) => println!("{agent}: entry points at {p}"),
            Err(e) => println!("{agent}: {e}"),
        }
    }
    if write {
        let p = home.join("config");
        let mut text = fs::read_to_string(&p).unwrap_or_default();
        for (key, value) in found {
            text = replace_config(&text, key, &value.to_string_lossy());
        }
        write_file(&p, &text)?;
    }
    Ok(())
}
fn replace_config(text: &str, key: &str, value: &str) -> String {
    let mut out = String::new();
    let mut replaced = false;
    for line in text.split_inclusive('\n') {
        if line.split_once('=').is_some_and(|(k, _)| k.trim() == key) {
            if !replaced {
                out.push_str(&format!("{key} = {value}\n"));
                replaced = true;
            }
        } else {
            out.push_str(line);
        }
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("{key} = {value}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            // macOS's clock moves in microseconds: tests running in parallel got one name.
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "tocapu-agents-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn prepare(t: &Temp) -> Vec<(PathBuf, String)> {
        let examples = [
            (
                "claude",
                "{\"other\":123456789012345678901,\"mcpServers\":{\"serena\":{\"command\":\"x\"}}}\n",
            ),
            ("codex", "# codex\n[mcp_servers.serena]\ncommand = 'x'\n"),
            (
                "opencode",
                "{\"mcp\":{\"servers\":{\"serena\":{\"command\":[\"x\"]}}},\"other\":true}\n",
            ),
            (
                "vibe",
                "# vibe\n[[mcp_servers]]\nname = \"serena\"\ncommand = 'x'\n",
            ),
        ];
        examples
            .into_iter()
            .map(|(agent, text)| {
                let p = path(&t.0, agent);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, text).unwrap();
                (p, text.into())
            })
            .collect()
    }
    #[test]
    fn opencode_entry_uses_only_keys_its_schema_allows() {
        let t = Temp::new();
        let original = prepare(&t);
        change(&t.0, &t.0.join("tocapu"), false, None, true).unwrap();
        let (p, _) = original
            .iter()
            .find(|(p, _)| p.to_string_lossy().contains("opencode"))
            .unwrap();
        let v = json::parse(&fs::read_to_string(p).unwrap()).unwrap();
        let entry = v
            .get("mcp")
            .and_then(|m| m.get("servers"))
            .and_then(|s| s.get("tocapu"))
            .unwrap();
        let allowed = [
            "type",
            "command",
            "cwd",
            "environment",
            "disabled",
            "codemode",
            "timeout",
            "protocol",
            "pool",
        ];
        match entry {
            json::Value::Obj(fields) => {
                for (key, _) in fields {
                    assert!(
                        allowed.contains(&key.as_str()),
                        "OpenCode refuses key {key}"
                    );
                }
            }
            other => panic!("not an object: {other:?}"),
        }
    }
    #[test]
    fn install_repeat_uninstall_preserves_other_servers_and_backups() {
        let t = Temp::new();
        let original = prepare(&t);
        let h = t.0.join("tocapu");
        change(&t.0, &h, false, None, true).unwrap();
        let first: Vec<_> = original
            .iter()
            .map(|(p, _)| fs::read_to_string(p).unwrap())
            .collect();
        for s in &first {
            assert!(s.contains("tocapu") && s.contains("serena"));
        }
        change(&t.0, &h, false, None, true).unwrap();
        for ((p, _), before) in original.iter().zip(first) {
            assert_eq!(fs::read_to_string(p).unwrap(), before);
        }
        assert_eq!(fs::read_dir(h.join("backups")).unwrap().count(), 4);
        change(&t.0, &h, false, None, false).unwrap();
        for (p, before) in original {
            let after = fs::read_to_string(&p).unwrap();
            if p.extension().unwrap() == "toml" {
                assert_eq!(after, before);
            } else {
                assert_eq!(json::parse(&after).unwrap(), json::parse(&before).unwrap());
            }
        }
    }
    #[cfg(unix)]
    #[test]
    fn install_keeps_permissions_and_links() {
        use std::os::unix::fs::PermissionsExt;
        let t = Temp::new();
        let files = prepare(&t);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for (i, (p, _)) in files.iter().enumerate() {
            let mode = if i % 2 == 0 { 0o600 } else { 0o644 };
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        }
        let link = &files[0].0;
        let real = t.0.join("dotfiles.json");
        fs::rename(link, &real).unwrap();
        std::os::unix::fs::symlink("dotfiles.json", link).unwrap();
        for install in [true, false] {
            change(&t.0, &t.0.join("tocapu"), false, None, install).unwrap();
            assert!(fs::symlink_metadata(link).unwrap().is_symlink());
            assert_eq!(
                fs::read_to_string(&real).unwrap().contains("tocapu"),
                install
            );
            for (i, (p, _)) in files.iter().enumerate() {
                assert_eq!(mode(p), if i % 2 == 0 { 0o600 } else { 0o644 }, "{p:?}");
            }
        }
        let new = t.0.join("new.json");
        write_file(&new, "{}").unwrap();
        assert_eq!(mode(&new), 0o600);
        fs::remove_file(&real).unwrap();
        assert!(
            write_file(link, "{}")
                .unwrap_err()
                .contains("leads nowhere")
        );
    }
    #[test]
    fn agent_filter_and_absent() {
        let t = Temp::new();
        let files = prepare(&t);
        let h = t.0.join("home");
        change(&t.0, &h, false, Some("codex"), true).unwrap();
        for (p, old) in files {
            if p.to_string_lossy().contains(".codex") {
                assert_ne!(fs::read_to_string(p).unwrap(), old);
            } else {
                assert_eq!(fs::read_to_string(p).unwrap(), old);
            }
        }
        let empty = Temp::new();
        change(&empty.0, &h, false, None, true).unwrap();
        assert!(!empty.0.join(".claude.json").exists());
    }
    #[test]
    fn config_keeps_other_lines() {
        let s = "# comment\nother = yes\nrust_analyzer = old\nlast = 2\n";
        assert_eq!(
            replace_config(s, "rust_analyzer", "new"),
            "# comment\nother = yes\nrust_analyzer = new\nlast = 2\n"
        );
    }
    #[test]
    fn doctor_write_preserves_unrelated_config() {
        let t = Temp::new();
        let home = t.0.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config"), "# retained\nother = keep\n").unwrap();
        doctor(&t.0, &home, true).unwrap();
        assert!(
            fs::read_to_string(home.join("config"))
                .unwrap()
                .starts_with("# retained\nother = keep\n")
        );
    }
    #[test]
    fn json_comments_are_refused() {
        assert!(json_edit("{ // comment\n}", &["mcp", "servers", "tocapu"], Some("{}")).is_err());
    }
}

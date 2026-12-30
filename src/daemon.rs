use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::RecvTimeoutError,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn log(home: &Path, file: &str, message: &str) {
    let _ = fs::create_dir_all(home.join("logs"));
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("logs").join(file))
    {
        let _ = writeln!(f, "{} {message}", seconds());
    }
}
pub fn lock(home: &Path) -> io::Result<Option<File>> {
    fs::create_dir_all(home)?;
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("daemon.lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}
pub fn run(home: &Path, started: &str, life: u64, idle: u64) -> Result<(), String> {
    let Some(lock_file) = lock(home).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    fs::write(
        home.join("daemon.pid"),
        format!(
            "pid = {}\nbuild = {}\nstarted_by = {started}\nstarted = {}\n",
            std::process::id(),
            env!("CARGO_PKG_VERSION"),
            seconds()
        ),
    )
    .map_err(|e| e.to_string())?;
    log(
        home,
        "daemon.log",
        &format!(
            "daemon started pid={} started_by={started}",
            std::process::id()
        ),
    );
    let listener = crate::pipe::Listener::bind(home).map_err(|e| e.to_string())?;
    let state = Arc::new(State {
        home: home.to_path_buf(),
        started: started.into(),
        shared: Arc::new(crate::tools::Shared::daemon(home.to_path_buf())),
        sessions: Mutex::new(HashMap::new()),
        idle: Mutex::new(Instant::now()),
        stopping: AtomicBool::new(false),
        ended: Mutex::new(false),
        had_session: AtomicBool::new(false),
        calls: Mutex::new(0),
    });
    let watcher = state.clone();
    thread::spawn(move || {
        let mut last_check = Instant::now() - Duration::from_secs(30);
        while !watcher.stopping.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
            let no_sessions = watcher.sessions.lock().unwrap().is_empty();
            let cold =
                no_sessions && watcher.idle.lock().unwrap().elapsed() >= Duration::from_secs(life);
            if last_check.elapsed() >= Duration::from_secs(30) || cold {
                if !no_sessions || cold {
                    watcher.shared.housekeep(Duration::from_secs(idle), cold);
                }
                last_check = Instant::now();
            }
            if no_sessions
                && (cold || watcher.had_session.load(Ordering::SeqCst))
                && !watcher.shared.has_servers()
            {
                watcher.shutdown();
            }
        }
    });
    while !state.stopping.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok(conn) if !state.stopping.load(Ordering::SeqCst) => {
                let state = state.clone();
                thread::spawn(move || serve_connection(conn, state));
            }
            Ok(_) => break,
            Err(e) => log(home, "daemon.log", &format!("accept failed: {e}")),
        }
    }
    drop(listener);
    drop(lock_file);
    let deadline = Instant::now() + Duration::from_secs(45);
    while *state.calls.lock().unwrap() != 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    state.shared.stop();
    let mut ended = state.ended.lock().unwrap();
    log(home, "daemon.log", "exit");
    *ended = true;
    Ok(())
}
type Session = (Arc<crate::tools::Tools>, String);
struct State {
    home: PathBuf,
    started: String,
    shared: Arc<crate::tools::Shared>,
    sessions: Mutex<HashMap<String, Session>>,
    idle: Mutex<Instant>,
    stopping: AtomicBool,
    /// The language servers are stopped too, and nothing is written to the home folder any more.
    ended: Mutex<bool>,
    had_session: AtomicBool,
    calls: Mutex<usize>,
}
impl State {
    fn shutdown(&self) {
        {
            let _calls = self.calls.lock().unwrap();
            self.stopping.store(true, Ordering::SeqCst);
        }
        let _ = crate::pipe::connect(&self.home, Duration::from_millis(100));
    }
    /// For the threads of connections: they can outlive `run`, and a line written then would bring back
    /// a home folder that is being deleted.
    fn log(&self, message: &str) {
        let ended = self.ended.lock().unwrap();
        if !*ended {
            log(&self.home, "daemon.log", message);
        }
    }
    /// Keeps the connection of `stop` open: it ends with this process, and that is how `stop` sees that
    /// all is over.
    fn wait_for_end(&self) {
        while !*self.ended.lock().unwrap() {
            thread::sleep(Duration::from_millis(20));
        }
        // The process is gone by then, unless the daemon runs inside another program (tests).
        thread::sleep(Duration::from_millis(500));
    }
}
fn object(fields: Vec<(&str, crate::json::Value)>) -> crate::json::Value {
    crate::json::Value::Obj(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
}
fn string(s: &str) -> crate::json::Value {
    crate::json::Value::Str(s.into())
}
pub fn newer(a: &str, b: &str) -> bool {
    let parse = |s: &str| {
        s.split('.')
            .map(|x| x.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let mut a = parse(a);
    let mut b = parse(b);
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}
fn serve_connection(mut conn: crate::pipe::Conn, state: Arc<State>) {
    use crate::{
        json::{self, Value},
        pipe,
    };
    let Ok(clone) = conn.try_clone() else { return };
    let mut reader = BufReader::new(clone);
    let Ok(Some(line)) = pipe::read_line(&mut reader) else {
        return;
    };
    let Ok(hello) = json::parse(&line) else {
        return;
    };
    let reply = |conn: &mut pipe::Conn, value: Value| {
        let _ = pipe::send_line(conn, &json::to_string(&value));
    };
    if hello.get("hello") != Some(&Value::Num(1.0))
        || newer(
            hello.str_at("build").unwrap_or(""),
            env!("CARGO_PKG_VERSION"),
        )
    {
        state.log("retire");
        reply(
            &mut conn,
            object(vec![
                ("retire", Value::Bool(true)),
                ("build", string(env!("CARGO_PKG_VERSION"))),
            ]),
        );
        state.shutdown();
        if hello.str_at("kind") == Some("admin") {
            state.wait_for_end();
        }
        return;
    }
    match hello.str_at("kind").unwrap_or("") {
        "session" => {
            let Some(id) = hello.str_at("session") else {
                return;
            };
            let root: Result<PathBuf, String> = match hello.str_at("root") {
                Some(root) => Ok(PathBuf::from(root)),
                None => Err(hello
                    .str_at("root_error")
                    .unwrap_or("Please specify --project")
                    .into()),
            };
            let description = root
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|e| e.clone());
            let tools = Arc::new(crate::tools::Tools::for_session(root, state.shared.clone()));
            state
                .sessions
                .lock()
                .unwrap()
                .insert(id.into(), (tools.clone(), description));
            state.had_session.store(true, Ordering::SeqCst);
            state.log(&format!("session opened {id}"));
            reply(
                &mut conn,
                object(vec![
                    ("ok", Value::Bool(true)),
                    ("build", string(env!("CARGO_PKG_VERSION"))),
                    ("pid", Value::Num(std::process::id() as f64)),
                ]),
            );
            let _ = pipe::read_line(&mut reader);
            let mut sessions = state.sessions.lock().unwrap();
            if sessions
                .get(id)
                .is_some_and(|(current, _)| Arc::ptr_eq(current, &tools))
            {
                sessions.remove(id);
            }
            if sessions.is_empty() {
                *state.idle.lock().unwrap() = Instant::now();
            }
            state.log(&format!("session closed {id}"));
        }
        "call" => {
            let tools = state
                .sessions
                .lock()
                .unwrap()
                .get(hello.str_at("session").unwrap_or(""))
                .map(|(tools, _)| tools.clone());
            if let Some(tools) = tools {
                {
                    let mut calls = state.calls.lock().unwrap();
                    if state.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    *calls += 1;
                }
                let result = tools.call(hello.str_at("tool").unwrap_or(""), hello.get("args"));
                if result.is_err() {
                    state.log("call failed");
                }
                let failed = result.is_err();
                let text = result.unwrap_or_else(|e| e);
                reply(
                    &mut conn,
                    object(vec![
                        ("text", string(&text)),
                        ("error", Value::Bool(failed)),
                    ]),
                );
                *state.calls.lock().unwrap() -= 1;
            } else {
                reply(
                    &mut conn,
                    object(vec![("unknown_session", Value::Bool(true))]),
                );
            }
        }
        "admin" => {
            let text = if hello.str_at("cmd") == Some("restart") {
                state.shared.restart();
                "language servers restarted on next call".to_string()
            } else if hello.str_at("cmd") == Some("stop") {
                "daemon stopped".to_string()
            } else {
                let sessions = state
                    .sessions
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(id, (_, root))| format!("{id} {root}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "build = {}\npid = {}\nstarted_by = {}\nsessions:\n{}\nservers:\n{}",
                    env!("CARGO_PKG_VERSION"),
                    std::process::id(),
                    state.started,
                    sessions,
                    state.shared.status_text()
                )
            };
            reply(&mut conn, object(vec![("text", string(&text))]));
            if hello.str_at("cmd") == Some("stop") {
                state.shutdown();
                state.shared.stop_indexing();
                state.wait_for_end();
            }
        }
        _ => (),
    }
}
fn admin(home: &Path, cmd: &str) -> Result<(), String> {
    use crate::{json, pipe};
    let Ok(mut conn) = pipe::connect(home, Duration::from_millis(100)) else {
        println!("no daemon");
        return Ok(());
    };
    let mut reader = BufReader::new(conn.try_clone().map_err(|e| e.to_string())?);
    let hello = object(vec![
        ("hello", json::Value::Num(1.0)),
        ("kind", string("admin")),
        ("build", string(env!("CARGO_PKG_VERSION"))),
        ("cmd", string(cmd)),
    ]);
    pipe::send_line(&mut conn, &json::to_string(&hello)).map_err(|e| e.to_string())?;
    let line = pipe::read_line(&mut reader)
        .map_err(|e| e.to_string())?
        .ok_or("no daemon")?;
    let answer = json::parse(&line).map_err(|e| e.to_string())?;
    let retired = answer.get("retire") == Some(&json::Value::Bool(true));
    if cmd == "stop" {
        // It finishes the calls it has (45 s at most) and stops its language servers; then the
        // connection ends with the process.
        let (ended, end) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = pipe::read_line(&mut reader);
            let _ = ended.send(());
        });
        if end.recv_timeout(Duration::from_secs(75)) == Err(RecvTimeoutError::Timeout) {
            println!("the daemon is still finishing its calls");
            return Ok(());
        }
    }
    println!(
        "{}",
        answer.str_at("text").unwrap_or(if retired {
            "daemon retired"
        } else {
            "no daemon"
        })
    );
    Ok(())
}
pub fn status(home: &Path) -> Result<(), String> {
    admin(home, "status")
}
pub fn restart(home: &Path) -> Result<(), String> {
    admin(home, "restart")
}
pub fn stop(home: &Path) -> Result<(), String> {
    admin(home, "stop")?;
    // `admin` waits for the end of the process, so that an update can delete the old program file. A
    // daemon of 0.2.1 or before closes the connection at once; its lock tells at least that it stops.
    let deadline = Instant::now() + Duration::from_secs(50);
    while matches!(lock(home), Ok(None)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
/// The program a daemon is started from. After an update this process runs from a file renamed to
/// `tocapu.exe.old-<n>` (install.ps1); the daemon must be the new build beside it.
pub fn program() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let name = exe.file_name().unwrap_or_default().to_string_lossy();
    if let Some((current, _)) = name.split_once(".old-") {
        let beside = exe.with_file_name(current);
        if beside.is_file() {
            return Ok(beside);
        }
    }
    Ok(exe)
}
fn spawn(home: &Path, args: &[&str]) -> io::Result<()> {
    let mut cmd = Command::new(program()?);
    cmd.args(args)
        .arg("--home")
        .arg(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000008 | 0x00000200 | 0x08000000);
    }
    cmd.spawn()?;
    Ok(())
}
pub fn intermediate(home: &Path) -> Result<(), String> {
    spawn(home, &["daemon", "--started-by", "intermediate"]).map_err(|e| e.to_string())
}
#[cfg(unix)]
pub fn detach(home: &Path) -> Result<(), String> {
    // not tested: no Mac in this step
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    if unsafe { setsid() } == -1 {
        return Err(io::Error::last_os_error().to_string());
    }
    spawn(home, &["daemon", "--started-by", "detach"]).map_err(|e| e.to_string())
}
#[cfg(not(unix))]
pub fn detach(_: &Path) -> Result<(), String> {
    Err("detach is only available on Unix".into())
}
#[cfg(windows)]
fn start(home: &Path) -> Result<&'static str, String> {
    use std::os::windows::process::CommandExt;
    let exe = program().map_err(|e| e.to_string())?;
    let command = format!(
        "\"{}\" daemon --home \"{}\" --started-by wmi",
        exe.display(),
        home.display()
    )
    .replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference = 'Stop'; $s = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{{ShowWindow=[uint16]0}}; $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='{command}'; ProcessStartupInformation=$s}}; exit [int]$r.ReturnValue"
    );
    let ps = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "C:\\Windows".into())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let ok = Command::new(ps)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        return Ok("wmi");
    }
    log(
        home,
        "front.log",
        "WMI failed; intermediate daemon will not outlive a session of an agent that uses a Job Object",
    );
    spawn(home, &["daemon-spawn"]).map_err(|e| e.to_string())?;
    Ok("intermediate")
}
#[cfg(unix)]
fn start(home: &Path) -> Result<&'static str, String> {
    spawn(home, &["daemon", "--detach"]).map_err(|e| e.to_string())?;
    Ok("detach")
}
#[cfg(not(any(unix, windows)))]
fn start(_: &Path) -> Result<&'static str, String> {
    Err("unsupported platform".into())
}
pub fn ensure(home: &Path) {
    let result = (|| -> Result<(), String> {
        if lock(home).map_err(|e| e.to_string())?.is_none() {
            return Ok(());
        }
        let start_time = Instant::now();
        let way = start(home)?;
        while start_time.elapsed() < Duration::from_secs(5) {
            if lock(home).map_err(|e| e.to_string())?.is_none() {
                log(
                    home,
                    "front.log",
                    &format!(
                        "daemon started via {way}, lock held after {} ms",
                        start_time.elapsed().as_millis()
                    ),
                );
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(format!(
            "daemon via {way} did not acquire lock within 5 seconds"
        ))
    })();
    if let Err(e) = result {
        log(home, "front.log", &format!("daemon start failed: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        json::{self, Value},
        pipe,
    };
    #[test]
    fn dotted_versions() {
        assert!(newer("1.10", "1.9.9"));
        assert!(!newer("1.0", "1.0.0"));
        assert!(!newer("0.9", "1.0"));
    }
    #[test]
    fn daemon_round_trip() {
        let home = std::env::temp_dir().join(format!(
            "tocapu-daemon-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let h = home.clone();
        let daemon = thread::spawn(move || run(&h, "direct", 60, 1800).unwrap());
        let until = Instant::now() + Duration::from_secs(5);
        let connect = || loop {
            if let Ok(c) = pipe::connect(&home, Duration::from_millis(50)) {
                break c;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(10));
        };
        let exchange = |conn: &mut pipe::Conn, value: Value| {
            pipe::send_line(conn, &json::to_string(&value)).unwrap();
            json::parse(
                &pipe::read_line(&mut BufReader::new(conn.try_clone().unwrap()))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
        };
        let hello = |kind: &str| {
            vec![
                ("hello", Value::Num(1.0)),
                ("kind", string(kind)),
                ("build", string(env!("CARGO_PKG_VERSION"))),
            ]
        };
        let mut session = connect();
        let mut fields = hello("session");
        fields.extend([
            ("session", string("test")),
            ("root", string(&home.to_string_lossy())),
        ]);
        assert_eq!(
            exchange(&mut session, object(fields)).get("ok"),
            Some(&Value::Bool(true))
        );
        let mut call = connect();
        let mut fields = hello("call");
        fields.extend([
            ("session", string("test")),
            ("tool", string("symbols")),
            ("args", object(vec![])),
        ]);
        let answer = exchange(&mut call, object(fields));
        assert_eq!(answer.get("error"), Some(&Value::Bool(true)));
        assert!(answer.str_at("text").unwrap().contains("path"));
        let mut call = connect();
        let mut fields = hello("call");
        fields.push(("session", string("missing")));
        assert_eq!(
            exchange(&mut call, object(fields)).get("unknown_session"),
            Some(&Value::Bool(true))
        );
        let mut admin = connect();
        let mut fields = hello("admin");
        fields.push(("cmd", string("status")));
        let answer = exchange(&mut admin, object(fields));
        assert!(answer.str_at("text").unwrap().contains("test"));
        assert!(answer.str_at("text").unwrap().contains("build"));
        let mut newer = connect();
        let fields = vec![
            ("hello", Value::Num(1.0)),
            ("kind", string("admin")),
            ("build", string("999999.0.0")),
        ];
        assert_eq!(
            exchange(&mut newer, object(fields)).get("retire"),
            Some(&Value::Bool(true))
        );
        // `tocapu stop` of an update: the connection ends when the daemon is done, not before.
        let _ = pipe::read_line(&mut BufReader::new(newer));
        let log = fs::read_to_string(home.join("logs/daemon.log")).unwrap();
        assert!(log.trim_end().ends_with(" exit"), "{log}");
        daemon.join().unwrap();
        // The thread of a session sees its end only now and must write nothing more.
        drop(session);
        thread::sleep(Duration::from_millis(300));
        let after = fs::read_to_string(home.join("logs/daemon.log")).unwrap();
        assert_eq!(after, log);
        let _ = fs::remove_dir_all(home); // Windows may still hold the log file
    }
}

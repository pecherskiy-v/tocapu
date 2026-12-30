mod agents;
mod confine;
mod daemon;
mod dart;
mod edit;
#[allow(dead_code)]
mod json;
mod lang;
mod lsp;
mod mcp;
mod php;
#[allow(dead_code, clippy::items_after_test_module)]
mod pipe;
mod python;
#[allow(dead_code)]
mod swift;
mod tools;
mod xcode;

use std::path::PathBuf;

fn main() {
    // `tocapu doctor | head`: the reader closing the pipe is not a crash.
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("failed printing to stdout") {
            std::process::exit(0);
        }
        default(info);
    }));
    let mut args = std::env::args_os().skip(1);
    let first = args.next().unwrap_or_else(|| usage());
    // Started by basedpyright in place of a Python interpreter: `-c <code>` or `-I -c <code>`.
    if let Some(dir) = std::env::var_os(python::ENV)
        && (first == "-c" || first == "-I")
    {
        let args: Vec<_> = std::iter::once(first).chain(args).collect();
        std::process::exit(python::run(&PathBuf::from(dir), &args));
    }
    // Asked for, these answer on stdout and succeed; usage() is for a command line that is wrong.
    match first.to_str() {
        Some("--version" | "-V") if args.len() == 0 => {
            println!("tocapu {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--help" | "-h") if args.len() == 0 => {
            println!("{USAGE}");
            return;
        }
        _ => {}
    }
    let mut user_home = None;
    let command = if first == "--user-home" {
        user_home = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())));
        args.next().unwrap_or_else(|| usage())
    } else {
        first
    };
    let mut home = None;
    let mut started = None;
    let mut life = 600;
    let mut idle = 1800;
    let mut detach = false;
    let mut no_daemon = false;
    let mut project = None;
    let mut probe_file = None;
    let mut agent = None;
    let mut write = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--no-daemon") if !no_daemon => no_daemon = true,
            Some("--user-home") if user_home.is_none() => {
                user_home = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            Some("--agent") if agent.is_none() => {
                agent = Some(
                    args.next()
                        .unwrap_or_else(|| usage())
                        .into_string()
                        .unwrap_or_else(|_| usage()),
                )
            }
            Some("--write") if !write => write = true,
            Some("--project") if project.is_none() => {
                project = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            Some(value)
                if command == "probe" && !value.starts_with('-') && probe_file.is_none() =>
            {
                probe_file = Some(value.to_string())
            }
            Some("--home") if home.is_none() => {
                home = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            Some("--started-by") if started.is_none() => {
                started = Some(
                    args.next()
                        .unwrap_or_else(|| usage())
                        .into_string()
                        .unwrap_or_else(|_| usage()),
                )
            }
            Some("--life") if life == 600 => {
                life = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
                    .unwrap_or_else(|| usage())
            }
            Some("--idle") if idle == 1800 => {
                idle = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
                    .unwrap_or_else(|| usage())
            }
            Some("--detach") if !detach => detach = true,
            // The install script says `stop --retire`; a stop already lets calls in flight finish.
            Some("--retire") if command == "stop" => {}
            _ => usage(),
        }
    }
    let explicit_home = home.is_some() || std::env::var_os("TOCAPU_HOME").is_some();
    #[allow(deprecated)]
    let user_home = user_home
        .or_else(|| std::env::var_os("TOCAPU_USER_HOME").map(PathBuf::from))
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| {
            eprintln!("user home unavailable");
            std::process::exit(1)
        });
    #[allow(deprecated)]
    let home = home
        .or_else(|| std::env::var_os("TOCAPU_HOME").map(PathBuf::from))
        .or_else(|| std::env::home_dir().map(|p| p.join(".tocapu")))
        .unwrap_or_else(|| {
            eprintln!("home directory unavailable");
            std::process::exit(1)
        });
    let result = match command.to_str() {
        Some("install" | "uninstall") if !write => agents::change(
            &user_home,
            &home,
            explicit_home,
            agent.as_deref(),
            command == "install",
        ),
        Some("doctor") if agent.is_none() => agents::doctor(&user_home, &home, write),
        Some("mcp") if started.is_none() && life == 600 && !detach => {
            mcp::run(home, no_daemon, project)
        }
        Some("probe") if !no_daemon && started.is_none() && life == 600 && !detach => {
            tools::probe(&probe_file.unwrap_or_else(|| usage()), project, home)
        }
        Some("daemon") if detach && started.is_none() && life == 600 => daemon::detach(&home),
        Some("daemon")
            if !detach
                && started
                    .as_deref()
                    .is_none_or(|s| ["wmi", "intermediate", "detach", "direct"].contains(&s)) =>
        {
            daemon::run(&home, started.as_deref().unwrap_or("direct"), life, idle)
        }
        Some("daemon-spawn") if started.is_none() && life == 600 && !detach => {
            daemon::intermediate(&home)
        }
        Some("status") if started.is_none() && life == 600 && !detach => daemon::status(&home),
        Some("restart") if started.is_none() && life == 600 && idle == 1800 && !detach => {
            daemon::restart(&home)
        }
        Some("stop") if started.is_none() && life == 600 && !detach => daemon::stop(&home),
        _ => usage(),
    };
    if let Err(e) = result {
        if !e.is_empty() {
            eprintln!("{e}");
        }
        std::process::exit(1);
    }
}
const USAGE: &str = "Usage: tocapu install [--agent NAME] [--home DIR] [--user-home DIR]\n       tocapu uninstall [--agent NAME] [--home DIR] [--user-home DIR]\n       tocapu doctor [--write] [--home DIR] [--user-home DIR]\n       tocapu mcp [--home DIR]\n       tocapu daemon [--home DIR] [--started-by METHOD] [--life SECONDS] [--idle SECONDS]\n       tocapu status [--home DIR]\n       tocapu restart [--home DIR]\n       tocapu stop [--home DIR]\n       tocapu daemon-spawn --home DIR\n       tocapu --version\n       tocapu --help";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

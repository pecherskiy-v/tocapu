# Tocapu: design

*Working name; the name is row 1 of §10. A Rust replacement for Serena: symbol-level reading and editing of code for coding agents, through language servers.*

**Status:** design only. No code exists. Nothing here is committed.
**Date:** 2026-12-14.
**Platforms:** Windows and macOS, both first-class. **Languages in the first version:** Rust, TypeScript (with JavaScript), Go, Python.

## Inputs, and how claims are marked

| Mark | Means |
|---|---|
| `S path:line` | Serena at tag `v2.1.0`, commit `5e4f5cd173c7ff3eed37ee3f1de6c266b937c5dc` (2026-10-19), https://github.com/oraios/serena. Read for ideas only; see Appendix A for what its licence allows |
| `LSP §name` | Language Server Protocol 3.17, https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/ , the section with that anchor. 3.18 changes nothing used here (its change log adds inline completion, snippet edits, text document content, folding refresh) |
| **probe** | Measured on the owner's PC (Windows 11) on 2026-12-14 against the real servers, with a throwaway client; results in Appendix B |
| **measured** | The baseline of §8.1: numbers taken on the same PC the same day by the owner's session and handed to this document; the raw runs are not in this repository, and step 0 of §9 takes them again with the harness |
| **docs** / **source** | The server's or agent's own documentation or source, with a link |
| *(tune)* | A number chosen by judgment. It is a starting value; §8 decides |
| **Open** | Not decided here; it has a row in §10 |
| **not verified** | Stated from reading, not from running. All of them are collected in §11 |

Each decision has the form: **Decision**, then **Source** (where the idea or the evidence comes from), then **Rejected** (what else was considered).

## Contents

0. What it is, and what it is not
1. Shape: processes, files, lifetimes
2. The tools
3. Edits
4. Languages
5. Dependencies
6. Security
7. Install and update
8. Measurement
9. Order of work
10. Decisions the owner has to make
11. Not verified
- Appendix A. Licence: what may be taken from Serena
- Appendix B. Probe results
- Appendix C. Serena's recorded failures, and where each is handled

---

## 0. What it is, and what it is not

A coding agent that edits code by line numbers or by search-and-replace has to read whole files to find a function, and has no way to ask "who calls this". A language server knows both. Tocapu puts seven operations of a language server behind an MCP server: outline a file, find a symbol, find its references, replace a declaration, insert next to one, rename across the project, and report diagnostics.

Serena does this today and is what the owner uses. What is wrong with it, as measured on his machine (§8.1): each agent session starts its own Python server (3.3 s) and its own language servers (the first call takes 21 s; a used session holds 170 to 390 MB); seven sessions hold about 1 GB; its tool list costs 26,000 characters in every session; an update while servers ran left the installation broken.

**What it is:**

- One binary, `tocapu`, no runtime to install.
- **One background process per user** that owns the language servers: one server per project, shared by every agent session on that project, shut down when idle.
- Seven tools, described in about 4,100 characters.
- Edits that are checked: the file is what the server analysed, the symbol is what the agent read, the write is atomic, and the errors the edit introduced come back in the same answer.

**What it is not:** a memory (Quipu is), a dashboard, a set of modes or prompts, a shell or file tool, an indexer with its own parser, a server for sixty languages, or a remote service. Anything listed here that turns out to be needed is added later with a measurement, not now.

---

## 1. Shape: processes, files, lifetimes

### 1.1 Processes

```
agent session A ── stdio (MCP) ── tocapu mcp ─┐
agent session B ── stdio (MCP) ── tocapu mcp ─┼─ pipe / socket ── tocapu daemon ─┬─ rust-analyzer   (G:/projects/quipu)
agent session C ── stdio (MCP) ── tocapu mcp ─┘                                  ├─ gopls           (G:/projects/x)
                                                                                 └─ node …ts-ls     (G:/projects/y/web)
```

One executable, three roles:

| Role | Started by | Lives | Does |
|---|---|---|---|
| `tocapu mcp` (the **front**) | each agent session, from its MCP configuration | as long as the session | speaks MCP on stdin and stdout; forwards tool calls to the daemon |
| `tocapu daemon` | a front that finds none running | until idle (§1.5) | owns the language servers, the open documents, the edits |
| `tocapu status`, `stop`, `restart`, `doctor`, `install`, `uninstall` | a person | one command | §7 |

- **Decision: one daemon per user and machine; every session talks to it.** **Source:** measured, a used Serena session holds 96 MB of Python plus 77 to 290 MB of rust-analyzer, and seven sessions about 1 GB, because each session has its own of everything (§8.1); the same language server can serve any number of sessions on a project, since it is the project that is loaded, not the session. Prior art: gopls has had exactly this since v0.5 (`gopls -remote=auto`, one shared daemon, exits after one idle minute: https://github.com/golang/tools/blob/master/gopls/doc/daemon.md), lspmux does it for rust-analyzer, sccache and Biome's daemon follow the same pattern. **Rejected:** a server per session, as Serena (it is the cost being removed); a daemon per project (two agents in two worktrees of one repository would still need a coordinator, and the count of processes grows with projects instead of staying at one).
- **Decision: the front implements MCP itself and forwards only `tools/call`.** `initialize`, `tools/list` and `ping` are answered from constants compiled into the binary, without the daemon. So a session starts in the time it takes to start a small native process, whatever state the daemon is in, and the tool list cannot differ between a session and the daemon. While it answers `initialize`, the front starts connecting to the daemon on a second thread, so the daemon is usually up before the first tool call. **Source:** measured, Serena answers `initialize` after 3.3 s; Quipu's MCP server, built the same way, after 0.01 s. Agents give a server 10 to 30 s to start (§7.2) and some start every configured server in every session. **Rejected:** a front that is a dumb pipe to the daemon (then a session cannot start while the daemon is starting or being replaced, and every MCP detail lives behind a second hop); agents connecting to the daemon directly over HTTP (each agent's HTTP MCP support differs and is newer than stdio; a listening TCP port is a security surface that a pipe is not, §6).
- **Decision: there is no in-process fallback.** If the daemon cannot be started or reached, a tool call fails with a message that says why and where the log is (§1.6). `tocapu mcp --no-daemon` runs the daemon's code inside the front; it exists for tests and for debugging, and nothing selects it automatically. **Rejected:** falling back silently to per-session servers: the user would be back at Serena's memory use without knowing, and two fallback sessions would edit the same project through two servers with no lock between them.
- **Threads in the front.** One thread reads standard input; each `tools/call` runs on its own thread, so a slow call does not hold up the next; answers are written under one lock. (Quipu's `src/mcp.rs` answers one request at a time; this is the part that differs.) A call the agent cancels (`notifications/cancelled`) is not interrupted in the first version: the front drops its answer when it comes, and the daemon's 45 s deadline (§1.5) bounds the work.
- **MCP revision.** The front implements the revisions that use `initialize` (the same list as Quipu's `src/mcp.rs`): `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`, `notifications/cancelled`. It answers with the protocol version the client asked for, as Quipu's server does. The 2026-07-28 revision removes `initialize` and sessions and adds a mandatory `server/discover`; Claude Code and OpenCode try `server/discover` first and fall back, Codex and Vibe use the older revision (**source**, agents' code, read 2026-12-14; **not verified** by running each). So: `server/discover` and every other unknown method get error `-32601`, and the front never exits on a method it does not know. The new revision is added when an agent stops speaking the old one.

### 1.2 Files on disk

Everything is under one directory in the user's home: `~/.tocapu/` (`%USERPROFILE%\.tocapu\` on Windows). The home directory comes from `std::env::home_dir`, which asks the operating system when the environment has no `HOME` or `USERPROFILE`; that matters because Codex and Vibe start MCP servers with a filtered environment (§7.2).

| Path | What | Written by |
|---|---|---|
| `config` | Optional. Lines of `key = value`: extra allowed roots, paths of language servers, limits. Absent means defaults | the user, `tocapu install`, `tocapu doctor --write` |
| `node-guard.js` | Loaded by Node before the TypeScript and Vue servers (§6.4); written again if it differs | daemon |
| `daemon.lock` | Empty. Held (an exclusive `File::try_lock`) by the running daemon for its whole life. On Windows a locked file cannot be read by others, hence the next row | daemon |
| `daemon.pid` | The daemon's process id, build, and how it was started; for `status` and `doctor` | daemon |
| `daemon.sock` | macOS: the Unix socket. If the path is longer than 100 bytes (the limit of `sun_path` on macOS is 104), `/tmp/tocapu-<uid>/daemon.sock` instead, in a directory created with mode 0700 and checked to be owned by the user | daemon |
| `logs/daemon.log` | One line per event: server started, loaded, stopped, crashed, call failed. Never file contents. Rotated at 5 MB *(tune)*, one old file kept | daemon |
| `logs/<language>-<hash of root>.log` | The last standard error output of each language server, capped the same way | daemon |

On Windows the endpoint is the named pipe `\\.\pipe\tocapu-<user SID>`; it is not a file.

- **Decision: nothing is written into the project.** No `.tocapu` directory, no cache, no project file. **Source:** Serena creates `.serena/` with a project file and symbol caches in every project it opens; in this very repository, empty apart from `.git`, `git status` shows `?? .serena/` because the owner's agent opened it. Its cache directory had to learn to work inside git worktrees (S `CHANGELOG.md:674-678`). **Rejected:** per-project configuration in the repository (a project file is content an agent or a stranger's pull request can change; it must never decide what the daemon runs, §6).
- **Decision: no symbol cache on disk.** Reasons and sources in §3.2. The language server kept alive by the daemon is the cache.
- **Configuration format:** `key = value` lines and `#` comments, read by twenty lines of code. Nothing in it is nested. **Rejected:** TOML or JSON for the tool's own configuration (a parser, or a dependency, for five flat keys).

### 1.3 Front and daemon: the protocol

Local only: a Unix domain socket on macOS, a named pipe on Windows (who may connect: §6). Messages are single lines of JSON, each ended by `\n`. Every connection is strictly request, then response; neither side ever reads and writes at the same time, which keeps a synchronous pipe handle on Windows safe to use from one thread.

There are three kinds of connection, named in the first line:

```
session   →  {"hello":1,"kind":"session","build":"0.1.0","pid":4242,"session":"4242-1765712345","root":"G:/projects/quipu","agent":"claude-code"}
          ←  {"ok":true,"build":"0.1.0","pid":777}
             … stays open and silent until the front exits …

call      →  {"hello":1,"kind":"call","build":"0.1.0","session":"4242-1765712345","tool":"find_symbol","args":{"name":"Store/open","body":true}}
          ←  {"text":"1 match\n…","error":false}
             … closed by the daemon …

admin     →  {"hello":1,"kind":"admin","build":"0.1.0","cmd":"status"}
          ←  {"text":"…"}
```

- The **session** connection tells the daemon that a session exists, what its root is (§1.4), and, by closing, that it is gone. The daemon keeps per-session state under the `session` id: the allowed roots and the set of symbol texts the session has seen (§3.3). The id is the front's process id and start time; it is a name, not a secret (§6).
- Each tool call is its own **call** connection, so calls of one session run in parallel without any multiplexing. If the front is gone when the answer is ready, the answer is dropped; an edit that was asked for is still completed. A `call` whose `session` the daemon does not know (the daemon was replaced meanwhile) is answered `{"unknown_session":true}`; the front sends its `session` hello again and repeats the call.
- **On Windows a pipe has instances.** The daemon creates the next instance before it hands a connected one to a worker thread, so there is always one to connect to. A front that finds all instances busy (error 231) waits with `WaitNamedPipe` and tries again. Neither "busy" nor "not found" means "no daemon": **the only test for "no daemon" is that the front itself can take `daemon.lock`** (it releases it at once and starts one).
- `hello` is the protocol number. It changes only when a message changes meaning. **Version rule:** if the numbers differ, or the front's `build` is newer than the daemon's, the daemon answers `{"retire":true}` and retires: at once it stops listening, closes its pipe or socket and releases `daemon.lock`, so that a new daemon can start immediately; calls that are reading are answered "the daemon was replaced; call again" (the front repeats a read once by itself, §1.6); a write that has passed its commit point (§3.4) is finished; then it stops its language servers and exits. The front starts a daemon from its own binary and connects. What a session had "seen" (§3.3) is lost with the old daemon, so the first `replace_symbol` of each symbol after an update is refused once and shows the text. If the front is the older one and the number is the same, it is served. If the front is older and the number differs, the answer is an error for the agent: "tocapu was updated; restart this session". So after an update there is one daemon, of the newest build, and no session is left talking to a daemon it does not understand (§7.3).
- **Source:** gopls and Biome put the version into the socket name, so two versions run side by side; here that would double the language servers after every update. Turborepo's daemon does a version hello like this one.
- **Rejected:** one multiplexed connection per session with request ids (on Windows a blocked read on a synchronous pipe handle blocks a write on the same handle from another thread, so it needs overlapped I/O or an async runtime; a connection per call needs neither. For the same reason a call is not cancelled by closing its handle from another thread); JSON-RPC or MCP itself as the inner protocol (the daemon would have to implement a second copy of things the front already answers; three message shapes do not need a framework); a binary format.

### 1.4 Projects and roots

There is no "activate project" (decision and sources in §2.1). Two different roots exist, and they are computed, not declared:

**The session root** is the directory the agent works in. The front takes it from, in order: the argument `--project <dir>`; the environment variable `CLAUDE_PROJECT_DIR`; its own working directory. If the result is the home directory, a filesystem root, or does not exist, the front refuses tool calls with a message asking for `--project`. A session may read and edit files under its session root and under any directory listed as `allow = <dir>` in the configuration, and nowhere else (§6). Tool paths are relative to the session root; an absolute path inside an allowed root is accepted too. This is what replaces Serena's `activate_project` for work in a second repository: `allow = G:\projects` once in the configuration (`tocapu doctor --write` offers it), then absolute paths.
- **Source:** MCP's `roots/list` is the designed answer, but only OpenCode implements it reliably and the 2026-07-28 revision deprecates it (**source**, agents' code; **not verified** by running each); every agent starts a stdio server in the project directory or lets the configuration set it. *That the working directory is the project in all four agents is **not verified**; it is the first thing step 1 of §9 checks.*

**A server root** is the directory a language server is started for. It is found from the file a call names, and **does not depend on the session**: walk up from the file to the nearest directory that contains `.git` (a directory or, in a worktree, a file), collecting the language's markers on the way; where there is no `.git` above the file, walk up to the session root and no further. So a session opened in a repository's top directory and one opened inside one of its crates name the same server root for the same file, and share the server.

| Language | Marker | Which one wins |
|---|---|---|
| Rust | `Cargo.toml` | the outermost one that has a `[workspace]` table; else the nearest |
| Go | `go.work`, `go.mod` | the outermost `go.work`; else the nearest `go.mod` |
| TypeScript | `tsconfig.json`, `jsconfig.json`, `package.json` | the outermost (tsserver handles the projects inside one root itself) |
| Python | `pyproject.toml`, `pyrightconfig.json` | the outermost. `setup.py`, `setup.cfg` and `requirements.txt` do not bound a root: a tool folder inside a repository that has them is imported as a package from the repository root (`tools.audio`), and a server started in it would miss the tests beside it. Two forms do bound one, because pyright finds their packages only from there: one of these files beside a `src/` folder, or beside `.venv/pyvenv.cfg`. What a folder is, only the imports say: when a folder above the root so found, or that folder itself, has `setup.py`, `setup.cfg` or `requirements.txt`, and a file of the repository imports the root by its path from the git root (`from lib.core import x`, and `lib/core.py` is there), the git root is the root (`python::imported_from`; that there is no such import is kept for 20 times as long as the search took). Measured with basedpyright 1.40 on 15 layouts: `rename` finds the use in each; without the look at the imports 3 or 5 of them failed, depending on the rule. With neither file the git root is the root, and pyright searches it with its defaults (a directory search is not refused for Python, §2.2) |
| Swift | `Package.swift`, `buildServer.json`, `compile_commands.json`, `project.yml`, `*.xcodeproj`, `*.xcworkspace` (macOS) | the nearest; with the first three sourcekit-lsp reads the project itself (a `buildServer.json` only with `swift.use_build_server = true`, a `compile_commands.json` only with `swift.use_project_flags = true`, §6.4), with the others tocapu builds an index first (§4.5). A project with sources outside of its folder (`../Shared`) has the folder above both as its root, for the files of either, as far up as the git root; what lies in a package stays the package's. With none of them the git root (without one, the session's root): loose files use those in the folders beside |
| any | none found | the directory where the walk stopped; the answer says so, because a server without its project file sees less |

The daemon keeps **one language server per (language, server root)**. Two sessions in one repository share it; two worktrees of one repository are two directories and get two servers.
- **Source:** S `CHANGELOG.md:674-678`: a Serena session started inside a git worktree was bound to the parent repository's project, "which could cause stale reads and misdirected edits"; `:984` and `:1156` are further activation fixes. The server root may lie above the session root (an agent started inside one crate of a workspace): the server then reads the workspace, but edits stay inside the session's allowed roots.
- **Rejected:** one server per session root with all languages' roots guessed at start (a monorepo has several, and most are never touched); asking the agent for the root.

### 1.5 Lifetime of a language server

States, per server:

```
absent ──first call──▶ starting ──initialize answered──▶ loading ──server-specific signal──▶ ready
   ▲                      │                                 │                                  │
   │                      └────────── failed ───────────────┴──────────── crashed ◀────────────┤
   │                                     │                                                     │
   └──── idle, evicted, or stopped ──────┴── after 3 failures in 5 minutes: broken ────────────┘
```

**Start.** On the first call that needs it. The command comes from the built-in table of §4 and the user's configuration, never from the project or the call (§6). It is started directly, without a shell, with the server root as working directory, no console window on Windows, standard error into its log, and `processId` set to the daemon's process id (the Node-based servers poll that process and exit when it is gone: **source** `vscode-languageserver-node/server/src/node/main.ts`). `initialize` must be answered within 30 s *(tune)*.
- **Source:** S `src/solidlsp/util/subprocess_util.py:241` starts servers through a shell (`shell=True`), and S `CHANGELOG.md:1116-1117` is a start failure on Windows caused by the shell that Claude Code configures.
- **Decision: no language server is started before it is needed.** A session that never calls a tool costs one front and, if it is the only one, the idle daemon. **Open** (row 10): starting the session root's servers when the session connects would hide the loading time of the first cross-file call; it would also start servers for the sessions that never use them, which is the memory this design exists to save. Off until §8.2 says otherwise.

**Readiness is two levels, not one.** The probe shows that servers answer some requests long before they are loaded, and what they answer too early is wrong without being an error:

| | Outline (`documentSymbol`) | Cross-file (`references`, `rename`, `workspace/symbol`) | "Loaded" means |
|---|---|---|---|
| rust-analyzer | right after `initialize` and `didOpen` (0.03 s, **probe**) | before loading: an empty answer, at once, no error (**probe**) | `experimental/serverStatus` with `quiescent: true` and `health` not `error` |
| gopls | blocks until packages are loaded (2.9 s cold on a small module, **probe**) | blocks, then correct | nothing to wait for: the request itself waits |
| typescript-language-server | right after `didOpen` | with default options: empty or partial until the project is loaded (**probe**) | with `tsserver.useSyntaxServer: "never"` the request itself waits (0.94 s, complete: **probe**) |
| pyright, basedpyright | after its settings are fetched (§4.4) | **not verified** | the answer to `workspace/configuration` has been sent and the first analysis progress has ended |

So `symbols`, `find_symbol` with a file as `path`, `replace_symbol` and `insert` need only the first level; `references`, `rename` and `find_symbol` over a directory or the project wait for the second. The second level is not a state reached once: it is checked on every such request against the server's current status (rust-analyzer goes back to loading after `Cargo.toml` changes).
- **Not verified for TypeScript:** the instant outline was probed with default options, where a syntax-only tsserver answers it. With `useSyntaxServer: "never"` (§4.2) the one tsserver may answer an outline only after it has loaded the project; on the small fixture it made no visible difference. Step 3 of §9 measures it on a large project; if outlines then wait, the syntax server is kept and cross-file requests wait for the progress end instead.
- **Source:** S `rust_analyzer.py:778-786` waits for the quiescent status, up to 120 s, before answering anything; that wait is most of the 21 s of the measured first call (the same server answers an outline 0.03 s after `didOpen`, **probe**). S `CHANGELOG.md:708-710`, `:503-509`, `:350-354` and `:296-299` are four successive repairs of the wait for tsserver's project load, each made because a cross-file query came back empty or incomplete without an error; the code is at S `typescript_language_server.py:499-540` and `:643-663`. S `gopls.py:330-331` treats gopls as ready at once, which is right only because gopls blocks.
- **Decision: a call waits at most 45 s *(tune)* for a server, then answers "still loading: <what the server last reported>, <seconds> so far; call again".** The server keeps loading; the next call finds it further along. 45 s is below the shortest tool timeout an agent applies (60 s, §7.2). **Source:** S `src/solidlsp/ls_process.py:41` (requests wait up to 300 s) and S `src/serena/config/serena_config.py:54` (240 s per tool), both longer than Codex and Vibe allow a tool to run. **Rejected:** answering with what the server has (an empty reference list from a server that has not loaded reads as "nobody calls this", and the agent deletes the function).

**Idle shutdown and limits** *(all tune)*: a server with no call for 30 minutes is stopped. At most 6 servers run; a seventh evicts the one unused longest (if all six are in a call, the call waits). When the last session disconnects, servers are kept for 10 minutes, so that an agent restart finds them warm; when no session and no server is left, the daemon exits. A stopped server costs its loading time again on the next call, nothing else: there is no state to lose.
- **Source:** gopls' shared daemon exits after 1 idle minute, lspmux after 5, sccache after 10. Serena has no idle shutdown; its servers live as long as the session.

**Stop.** `shutdown` request, 2 s for the answer, `exit`, 1 s, then the process tree is killed (S `ls.py:3305-3317` uses the same 2 s).

**The process tree.** Language servers start children: rust-analyzer starts `cargo` and proc-macro servers, typescript-language-server starts one or two `tsserver` processes, gopls starts `go`. On Windows each server is put in its own Job Object with kill-on-close: ending the job ends the tree, and if the daemon dies the handle closes and the operating system does it. On macOS each server is started in its own process group, which is signalled as a whole; if the daemon dies, the servers see their standard input close and exit (all four do: **source**, their main loops). **Source:** S `subprocess_util.py:287-437` (walks the tree with psutil); S `CHANGELOG.md:100-101` (grandchildren left as zombies) and `:510-511` (servers orphaned when Serena itself was killed) are what happens without it.

**Crash.** The reader thread sees end of file or the process exits. Calls in flight get "the language server stopped; it is being restarted; call again" (a write that had not reached its commit point changed nothing). The server is restarted on the next call, with a pause of 1, 5 and 25 s after repeated failures. Three failures within 5 minutes *(tune)* mark it **broken**: calls answer at once with the last lines of its log and "run `tocapu doctor`", and one new attempt is allowed every 10 minutes. `tocapu restart` clears it. **Source:** VS Code's client gives up after 5 crashes in 3 minutes (`vscode-languageserver-node/client/src/common/client.ts`); S `src/serena/tools/tools_base.py:350-360` restarts and retries once inside the call; S `typescript_language_server.py:91-103` recognises tsserver's crash message.

**Hung.** A request not answered when the call's deadline comes is cancelled with `$/cancelRequest` and the call answers "call again". A server that is only silent is left alone: one that loads a large project is silent for minutes and looks the same. `tocapu restart [<root>]` kills and restarts; the log shows how long each request waited. **Source:** S `tools_base.py:388-398` (a tool timeout that leaves the server as it is). **Rejected for now:** killing a server after a silent period (it would kill typescript-language-server during a long project load, which reports only a begin and an end).

**A server that does not read its input** is another matter, and is detected. A pipe holds some kilobytes; a write to a full one blocks with no deadline, so one `didOpen` of a large file could hold a call, the lock on edits and `tocapu stop` for ever (reproduced on macOS: no answer in 100 s, the daemon alive after `stop`). Therefore:
- **Decision: every server has a writer thread and a queue.** A call puts its message in the queue and never waits for the pipe; its own deadline bounds the wait for the answer. The reader thread answers the server's requests through the same queue, so the two sides can never wait for each other's full pipe. The order in the queue is the order of the calls.
- **Decision: a server that takes nothing of a waiting message for 120 s *(tune)* is stuck.** That is twice the longest call: a server with one thread reads nothing while it works, and may be busy for more than a minute. The message is written in pieces of 16 KB and each piece restarts the clock, so a slow reader is not taken for a stuck one. `tocapu status` shows "not reading its input for N s" from 5 s on; the next call after 120 s replaces the server, and it counts as a failure like a crash. What was still in the queue is dropped with it; the new server gets the files as they are on disk. At most 64 MB may wait; beyond that calls are refused.
- `tocapu stop` returns when the language servers have ended too, not only the daemon's lock: the daemon keeps the connection of `stop` open until then.
- **Rejected:** a non-blocking pipe with a deadline for each write: two different system interfaces on macOS and Windows, and a message cut off in the middle leaves the server unusable anyway.

### 1.6 When the daemon is not there

| Situation | What the front does |
|---|---|
| No daemon: the front could take `daemon.lock` (first session, or the daemon exited idle) | starts one, then tries to connect every 20 ms for up to 5 s *(tune)* |
| Two fronts start one at the same moment | both start a daemon; the one that does not get `daemon.lock` exits silently; both fronts connect to the other |
| A stale socket file from a daemon that was killed (macOS) | the new daemon holds the lock, so it knows the file is dead: it removes it and binds |
| The daemon answers `retire` | the old daemon has released the lock and the name by then (§1.3): starts its own build at once |
| The daemon dies during a **read** call | starts a new one and repeats the call once |
| The daemon dies during a **write** call | does not repeat it. Answers: "the daemon stopped during this edit. The file is either unchanged or completely changed, never half; read the symbol again." That statement is what the atomic write of §3.4 buys. For `rename`: "some files may be renamed and others not; look at the working tree's diff" |
| The daemon cannot be started within 5 s | every tool call answers with the reason, the path of `logs/daemon.log`, and "run `tocapu doctor`". The session itself stays up |

**Starting a daemon that outlives the session** is the one place where the two platforms differ deeply, and on Windows it was tested (Appendix B, "process tests"):

- Agents on Windows stop an MCP server by killing its process tree (Claude Code and OpenCode: `taskkill /PID … /T /F`) or by having put it in a Job Object that kills everything in it (Codex, Vibe) (**source**, agents' code; **not verified** against the running agents). A daemon started as an ordinary child dies with the first session that ends.
- **Probe:** a detached child dies in both cases. A child started by an intermediate process that exits at once survives the tree kill and dies with the job. `CREATE_BREAKAWAY_FROM_JOB` is refused (error 5) when the job does not allow it. A process created through WMI (`Win32_Process.Create`) is a child of the WMI service, not of the front: it **survives both**. Starting it that way costs 0.3 s.
- **Decision (Windows):** the front starts the daemon through WMI, by running `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile -NonInteractive -Command Invoke-CimMethod …Win32_Process Create…` with the daemon's command line. PowerShell is started without a window (`CREATE_NO_WINDOW`), and the WMI call passes a `Win32_ProcessStartup` with `ShowWindow = 0`, since a console program created this way would otherwise open a console window (**not verified**: the test used stand-ins and did not record whether a window appeared). If that fails (PowerShell or WMI disabled by policy), it falls back to the intermediate process, which is enough for Claude Code and OpenCode, and writes to the log that the daemon will not outlive a session of an agent that uses a job. 0.3 s is paid once per daemon, not per session. `tocapu doctor` reports which way worked.
- **Decision (macOS):** the front runs `tocapu daemon --detach`, which starts the real daemon in a new session (`setsid`) with standard input, output and error closed, and exits; the daemon is then a child of launchd and outside the process group an agent signals. **Not verified**: no Mac was available in this session; it is the standard way to make a daemon and step 6 of §9 tests it under each agent.
- **Rejected:** registering the daemon to start at logon (a Scheduled Task, a Run key, a launchd agent). It works and needs no trick, but it changes the user's system at install time and keeps a process running for people who are not using it. It is the fallback if the tested way fails under a real agent, and the owner's decision (row 4 of §10). **Rejected:** a Windows service (needs administrator rights and runs as another account).

---

## 2. The tools

### 2.1 Seven tools, and what is left out

| Tool | Does | LSP requests behind it |
|---|---|---|
| `symbols` | outline of one file | `textDocument/documentSymbol` |
| `find_symbol` | find symbols by name; optionally their source | `path` is a file: `documentSymbol` alone. Otherwise `workspace/symbol` with the last name as the query, results kept if their file is under `path` (a directory) or anywhere (no `path`), then `documentSymbol` on each file found, to build name paths and texts |
| `references` | every reference to one symbol | `textDocument/references` (for PHP with `includeDeclaration: true`, since Intelephense leaves `use` lines out otherwise; the declaration is taken out of the answer), then `documentSymbol` on each file that has one, for the enclosing symbol |
| `replace_symbol` | replace one declaration | `documentSymbol`; the write is ours (§3) |
| `insert` | add lines before or after a declaration | `documentSymbol`; the write is ours |
| `rename` | rename across the project | `textDocument/prepareRename`, `textDocument/rename`; the write is ours |
| `diagnostics` | errors and warnings of one file | `textDocument/diagnostic` where the server has it, else `textDocument/publishDiagnostics` (§3.6) |

- **Decision: seven tools, and `insert` is one tool with `where`.** **Source:** the owner's list; Serena lists 21 tools in 26,000 characters (measured, §8.1), of which the symbol tools are `get_symbols_overview`, `find_symbol`, `find_referencing_symbols`, `find_declaration`, `find_implementations`, `get_diagnostics_for_file`, `replace_symbol_body`, `insert_after_symbol`, `insert_before_symbol`, `rename_symbol`, `safe_delete_symbol` (S `src/serena/tools/symbol_tools.py:45-468`). **Rejected:** memory tools (Quipu does that), onboarding and mode tools, a shell tool, line and regex editing tools (the agent has its own Edit), `restart_language_server` as a tool (the daemon restarts servers itself, §1.5; a person has `tocapu restart`), `safe_delete_symbol` (it is `references` followed by the agent's own edit), `find_declaration` and `find_implementations` (**Open**, §10 row 6: cheap to add, but each tool costs description characters in every session, so they wait for a measured need).
- **Decision: no project activation.** A call is about a file; the file decides the language server and its root (§1.4). **Source:** the owner's own rule file has to say "Serena holds one project: `activate_project`" and explain the error that follows from forgetting it; S `CHANGELOG.md:674-678` (a session inside a git worktree was bound to the parent repository: "stale reads and misdirected edits"), `:984`, `:1156`, `:651-652` are all activation bugs. **Rejected:** `activate_project` and a per-session active project.

### 2.2 How a symbol is addressed

By **file** and **name path**, optionally narrowed by **kind** (searching) or **line** (picking one of several).

- The name path is the chain of enclosing symbol names inside one file, joined by `/`: `Parser/parse`. A pattern matches a symbol whose path **ends** with it (`parse` and `Parser/parse` both match `mod/Parser/parse`); a leading `/` anchors it at the file's top level. `substring: true` lets the last component match as a substring. Matching is case-sensitive.
  **Source (idea only, GPL code not copied):** S `src/serena/symbol.py:145-159` (suffix, absolute and substring patterns). The separator stays `/` because no supported language allows it in an identifier and agents already know the form.
- **What a name is, per language** (so that `Type/method` works everywhere):
  - Rust: rust-analyzer names impl blocks `impl Foo` and `impl Greet for Foo` (probe, Appendix B). A pattern component that is **not the last** (`Foo` in `Foo/new`) matches a container named `Foo`, `impl Foo` or `impl … for Foo` (generic parameters ignored); the last component matches names exactly, so `Foo` alone is the struct. Output prints the server's own name, so `impl Greet for Foo/hi` and `impl Foo/hi` stay distinguishable.
  - Go: gopls reports methods as top-level symbols named `(*Server).Start` and `(Server).Stop` (probe). They are given the name path `Server/Start`. Serena keeps only `Start` (S `src/solidlsp/language_servers/gopls.py:208-210`), which loses the receiver.
  - TypeScript and Python: names as the server reports them.
- **Ambiguity is never resolved by guessing.** If a pattern matches more than one symbol where exactly one is needed (`references`, `replace_symbol`, `insert`, `rename`), the tool changes nothing and lists the candidates as `path:line  kind  name path`, where the line is the line of the symbol's name; the caller repeats the call with `line`, which selects the candidate whose text contains that line (so the name's line, or the first line of its doc comment, both work). This covers TypeScript overloads (three symbols with one name, probe), two Rust impls with a method of the same name, and same-named symbols in different scopes.
  **Rejected:** Serena's overload index `name[2]` (S `symbol.py:151-158`, `CHANGELOG.md:1006-1009`): the index means nothing to a reader and shifts when a declaration is added above. A line is what the candidate list already shows.
- **Kinds.** `kind` takes ten words; the server's `SymbolKind` (LSP §symbolKind) maps to them so:

  | Word | LSP kinds |
  |---|---|
  | `function` | Function |
  | `method` | Method, Constructor |
  | `class` | Class |
  | `struct` | Struct |
  | `enum` | Enum |
  | `interface` | Interface (a Rust trait is reported as one) |
  | `constant` | Constant |
  | `variable` | Variable |
  | `field` | Field, Property, EnumMember |
  | `module` | Module, Namespace, Package |

  Any other kind is printed by its LSP name in lower case and cannot be filtered for; rust-analyzer's impl blocks (kind Object) are printed as `impl`.
- **A search through `workspace/symbol` can be incomplete, and says so.** rust-analyzer returns at most 128 results and gopls 100 (**source**, §4); when an answer has exactly that many, the output ends "the server's limit was reached; narrow with `path`". typescript-language-server searches only projects that have a file open: before a search the daemon opens one source file beside each `tsconfig.json` or `jsconfig.json` under the server root, up to 16 *(tune)*, and says so when there are more (**not verified** that this is enough to load each project).
- Lines are 1-based everywhere, as editors and compilers print them. Columns are never asked from the agent. **Source:** S `CHANGELOG.md:897` (one Serena tool returned 1-based lines while the rest were 0-based).

### 2.3 Outputs and limits

Plain text, not JSON: the reader is a model and every quote and brace is paid for. Paths are relative to the session root with `/` on both platforms; a file outside it is printed absolute.

```
symbols src/lsp/client.rs
  src/lsp/client.rs · rust · 412 lines
  struct Client 12-30
    field out 14
  impl Client 32-210
    function new 33-58
    method request 60-120
  enum State 212-220

find_symbol name=Client/request body=true
  1 match
  src/lsp/client.rs:61 method impl Client/request 60-120
  <<<
      /// Sends one request and waits for its answer.
      pub fn request(&mut self, method: &str, params: Value) -> Result<Value, Error> {
          …
      }
  >>>

references name=Client/request path=src/lsp/client.rs
  14 references to impl Client/request in 5 files
  src/daemon.rs
    88   serve            let r = client.request("textDocument/references", p)?;
    132  serve            client.request(m, p)
  src/edit.rs
    41   apply            …
  (2 more in files outside the project: C:/Users/…/registry/…/lib.rs)

replace_symbol …
  replaced impl Client/request, src/lsp/client.rs 60-120 → 60-131
  new errors: 1 (rust-analyzer; cargo check not waited for)
    E 74:21 mismatched types: expected `Value`, found `&str` [E0308]

rename name=Client/request new_name=call
  renamed impl Client/request → call: 15 edits in 6 files
    src/lsp/client.rs 1 · src/daemon.rs 2 · src/edit.rs 9 · …
  new errors: none

diagnostics src/lib.rs
  src/lib.rs: 1 error, 1 warning (rust-analyzer)
    E 120:9 mismatched types: expected usize, found &str [E0308]
    W 14:5 unused variable: `x`
```

- **Every output has a hard ceiling of 20,000 characters *(tune)*, and a result over it is cut, never withheld.** The cut is at a line boundary and the last line says what was left out and how to narrow the call (`path`, `kind`, `max`, `depth`). `find_symbol` with `body` that does not fit returns the list without bodies and says so. **Source:** Serena's default is 150,000 characters (S `src/serena/config/serena_config.py:922`) and an overview longer than the limit returns "no content" (S `symbol_tools.py:65-67`), which costs a second call; its limit was lowered once already for clients' token caps (S `CHANGELOG.md:1043`). *(The agents' own caps on tool output are in §7.2.)* **Rejected:** a `max_answer_chars` parameter on every tool (S `symbol_tools.py:56`, `:95`, `:175`): it is description text in every session for a knob the tool description itself tells the model not to touch.
- `find_symbol` returns at most `max` matches (20) and says how many more there were. `references` returns at most `max` (100), whole files first, and always the true total.
- A failure is an MCP tool result with `isError: true` and one or two sentences: what was refused, that nothing was changed, and what to do. The cases are listed in §3.8. Protocol-level JSON-RPC errors are kept for malformed requests.
- **`symbols` on a directory is not in v1.** The agent has `ls` and `find_symbol path=<dir>`.

### 2.4 The descriptions, in full

This is everything `tools/list` returns, with `*` marking required parameters. Read tools carry `annotations.readOnlyHint: true`, the others `false`.

```
symbols  (read-only)
  Outline of one source file: its symbols as a tree, with kinds and line ranges. Cheaper than reading the file.
    path*: string — File, relative to the project root.
    depth: integer — Levels of nesting (default 2).

find_symbol  (read-only)
  Find symbols by name path: `parse`, `Parser/parse` (matches any symbol whose path ends so), or `/Parser/parse` (from the file's top level). With `body`, returns each match's source: exactly the text replace_symbol replaces.
    name*: string — Name path.
    path: string — File or directory to search. Default: the whole project, through the language server's index.
    kind: string — Only this kind: function, method, class, struct, enum, interface, constant, variable, field, module.
    substring: boolean — Match the last name as a substring.
    body: boolean — Include source text.
    max: integer — Most matches (default 20).

references  (read-only)
  Every reference to a symbol in the project, grouped by file: line, enclosing symbol, and the line's text.
    name*: string — Name path of the symbol.
    path*: string — File that declares it.
    line: integer — A line inside it, if `name` is ambiguous.
    max: integer — Most references (default 100).

replace_symbol
  Replace a symbol's whole declaration (doc comment, signature, body) with `text`. A symbol this session has not read with find_symbol `body`, or that changed since, is returned instead of replaced. Returns the file's new diagnostics.
    name*: string — Name path of the symbol.
    path*: string — File that declares it.
    text*: string — The complete new declaration.
    line: integer — A line inside it, if `name` is ambiguous.

insert
  Insert `text` as whole lines before or after a symbol's declaration. Returns the file's new diagnostics.
    name*: string — Name path of the symbol.
    path*: string — File that declares it.
    where*: "before"|"after"
    text*: string — Code to insert.
    line: integer — A line inside it, if `name` is ambiguous.

rename
  Rename a symbol everywhere in the project, through the language server. All or nothing: refused if a file it would change is outside the project or cannot be written. Returns the files changed and their new diagnostics.
    name*: string — Name path of the symbol.
    path*: string — File that declares it.
    new_name*: string
    line: integer — A line inside it, if `name` is ambiguous.

diagnostics  (read-only)
  Errors and warnings the language server reports for a file as it is on disk now.
    path*: string — File, relative to the project root.
    errors_only: boolean — Leave out warnings.
```

The `initialize` result carries these `instructions`:

```
Symbol-level reading and editing through language servers (Rust, TypeScript/JavaScript, Go, Python). Paths are relative to the project root. Read a symbol with find_symbol and body before replace_symbol. An error that says a server is still loading means: call again.
```

**Size:** the `tools/list` result is **4,113 characters** of compact JSON for 7 tools (counted from the JSON these lines generate; the descriptions alone are 1,072), plus 267 for the instructions. Serena 2.1.0: 21 tools, 26,000 characters (§8.1). Codex, OpenCode and Vibe put the whole list into every session; Claude Code defers tool definitions until they are searched for, so there the saving is smaller. The number is a test: CI fails if `tools/list` grows past 4,500 characters.

- **Decision: descriptions say what a tool returns and what it refuses, in one or two sentences; the name path is explained once, in `find_symbol`.** **Source:** S `symbol_tools.py:97-134` spends about 2,400 characters on `find_symbol` alone, repeating the name-path rules that three other tools also need.
- **Not sent:** `outputSchema` and `structuredContent` (text is the product; Serena turned structured output off for Claude Code, "which does not unpack it", S `CHANGELOG.md:654-655`), `title`, prompts, resources.

---

## 3. Edits

### 3.1 One invariant: what is shown is what is replaced

For every symbol there is one **symbol text**: a run of whole lines. `find_symbol` with `body` prints exactly those lines, `replace_symbol` replaces exactly those lines, `insert` puts its lines directly above or below them. If that holds for every symbol, an edit can lose or duplicate nothing, whatever the language server's idea of a range is. It is the property the suite in §8.3 tests on every symbol of real repositories (read the text, write the same text back, the file must not change by a byte).

- **Source:** every range bug in Serena's history is a break of this symmetry, not of range arithmetic: gopls ranges start after `type`/`var`/`const`, so a body that naturally included the keyword produced `type type Foo` (S `CHANGELOG.md:577-581`, fixed in `gopls.py:247-297`); a Dart server returned only the name as the body (`:969`); `replace_symbol_body` changed the whitespace around the symbol (`:1160`); a range ending one column late ate the blank line after the last function (`:255-260`). Its tool text still has to warn the model to retrieve the body first to "know what constitutes the body" (S `symbol_tools.py:366-367`).
- **Rejected:** replacing the server's `range` as reported (Serena's base behaviour, S `src/serena/symbol.py:276-295`, `code_editor.py:110-128`). The probe (Appendix B) shows why it cannot be right across servers: rust-analyzer includes doc comments, attributes and the trailing `;`; gopls starts at `func` but after `type`, `var`, `const`, and never includes the doc comment; typescript-language-server includes `export` for functions and classes but reports `export const arrow = …;` as `arrow = …`, without `export const` and without the `;`.

### 3.2 Finding the symbol text

1. Bring the server's copy of the file in line with the disk (§3.5) and ask `textDocument/documentSymbol`. The answer must be hierarchical `DocumentSymbol[]`; a flat `SymbolInformation[]` is good enough for reading and is refused for editing (LSP 3.17 §Document Symbols: `SymbolInformation` has no `selectionRange` and its range is only a location).
2. Convert `range` and `selectionRange` to byte offsets in the bytes read from disk, in the position encoding negotiated with that server (§4.0).
3. Check **the symbol being edited** (not the whole answer): both ranges inside the file, `selectionRange` inside `range`, and the symbol's own name (for gopls the part after the last `.`) present in the text at `selectionRange`. The last test is "present in", not "equal to": for the second and third overload of a TypeScript function the server gives `selectionRange` equal to `range` (**probe**). If the check fails, this edit is refused: the server and the file disagree. Other symbols of the file are unaffected. (A range ending at line count + 0, meaning "to end of file", is accepted: S `src/solidlsp/ls.py:252-272`, `CHANGELOG.md:555-559`.)
4. **Widen to the declaration, by a per-language table, on the range's own first and last line only:**

   | Server | Observed (Appendix B) | Rule |
   |---|---|---|
   | gopls | `type X …`, `var x = …`, `const X = …` start at the identifier | the text before the range on its first line may be `type`, `var` or `const` plus spaces; it joins the symbol |
   | typescript-language-server | `export const a = …;` is reported as `a = …` | the text before may be any of `export`, `default`, `declare`, `const`, `let`, `var`; a `;` directly after the range joins the symbol |
   | rust-analyzer | struct fields and enum variants exclude their `,` | a `,` directly after the range joins the symbol |
   | all | | after that, only spaces and a line comment may remain on the last line, and only spaces before the first |

   Anything else on those lines means the symbol **shares its line** with other code (`const local = 1, other = 2;`, `enum E { A, B }`, two statements on one line) and is not editable as a symbol: the tool says so and the agent edits the text itself.
5. **Take the attached lines above:** lines directly above the first line, with no blank line between, that are comments, attributes or decorators at the symbol's indentation. A block comment is taken whole: if the line above ends with `*/`, go up to the line that opens it with `/*`, and compare indentation on that opening line only (the continuation lines of a JSDoc block are indented one space more). The forms are (`//`, `/* … */`, `///`, `#[…]` in Rust; `//`, `/* … */` in Go; `//`, `/** … */`, `@…` in TypeScript; `#`, `@…` in Python). They join the symbol. So a Go doc comment and a JSDoc block belong to their function exactly as a Rust doc comment already does in rust-analyzer's own range, and "insert before" cannot land between a comment and the thing it documents.
   **Source:** Serena inserts at the symbol's first line (S `code_editor.py:187-213`), which for gopls and typescript-language-server is below the doc comment (probe). **Rejected:** leaving doc comments out for some servers and in for others, which is what following each server's range gives.
6. The symbol text is the whole lines from the first to the last.

Every row of the table and every comment form has a fixture: a file, a symbol, the expected first and last line. A new server version that changes a range fails a fixture, not a user's file.

- **Decision: text rules on top of the server's range, no parser of our own.** **Rejected:** tree-sitter grammars for the four languages to compute ranges independently (four C grammars to build and ship, and a second opinion that can itself disagree with the server).
- **Rejected:** a disk cache of symbols. Serena keeps two pickle files per language server (S `ls.py:365-373`) because its name search asks `documentSymbol` for every file of the project (S `ls.py:2200-2232`); the price is a version scheme that must be bumped whenever a range fix changes (S `ls.py:3072-3106`, and `gopls.py:219`: "IMPORTANT: Update `_document_symbols_cache_fingerprint()` when changing this method") and six changelog fixes (`:261-264`, `:364-367`, `:378-380`, `:562-563`, `:925`). Here the language server stays alive in the daemon and is the cache; the daemon keeps symbol trees only in memory, keyed by the hash of the file's bytes.

### 3.3 The file has not changed since it was read

Two checks, for two different dangers.

**(a) The server and the disk agree, in every call that writes.** The ranges come from a `documentSymbol` answer for exactly the bytes that will be edited: the daemon reads the file, hashes it, makes the server's document equal to it (§3.5), computes the new bytes in memory, and immediately before the rename (§3.4) reads the file's size, modification time and hash again. If they differ, the whole call is redone once from the start; if they differ again it is refused ("the file is being changed by something else"). Edits of one file are serialised by a lock in the daemon, held from the read of the file to the rename of §3.4 and to the message that gives the server the new text (the wait for the diagnostics after it is outside); `rename` locks its whole project, and two locks exclude each other when one path contains the other. They are given in the order of arrival, so that later edits of other files cannot keep a rename waiting. An edit waits for the lock no longer than its own deadline, then answers that nothing was changed. One lock for the whole daemon was **rejected** after a server that did not answer held up the edits of every other project; reads are not locked.

**(b) The session has seen what it is about to overwrite, for `replace_symbol`.** The daemon keeps, per agent session, a set of hashes of (file path, symbol text) that the session has been shown: by `find_symbol` with `body` (when the body was not cut), by a `replace_symbol` or `insert` it made (the symbol text as it is in the file after the write, computed again by §3.2, not the `text` the agent sent, which was re-indented), and by a refusal that printed the text. `replace_symbol` computes the current symbol text; if its hash is not in the set, nothing is written and the answer is the current text with one line saying why. The hash is now in the set, so the same call succeeds if the agent still wants it.
- This catches both cases with one rule: the agent never read the symbol through this tool (it read the file some other way, or is writing from memory), and the symbol changed after it read it (another session, the user's editor, `git checkout`).
- The set is in memory, at most 4,096 entries per session, gone when the session's connection closes or the daemon is replaced (§1.3).
- **Source:** Serena asks the model to do this and cannot check it (S `symbol_tools.py:366-367`); its `replace_in_files` got a stale-selection check only in v2.0.0 (S `CHANGELOG.md:156-157`); its file buffer trusts modification times (S `ls.py:186-207`). Claude Code's own Edit tool refuses a file that was not read or has changed since, so agents already handle this refusal.
- **Rejected:** a `rev` token returned by reads and required by writes: every read result grows, the model must carry the token, and a token per file would refuse an edit because an unrelated function changed. **Rejected:** allowing the first unseen replace: it is exactly the case where an agent overwrites a function from memory. **Open** (§10 row 5): the owner may prefer check (b) to be a warning; the refusal count per session is measured in §8.4.
- `insert` and `rename` do not destroy text the agent composed against, so they need only (a).

### 3.4 Writing a file

- **Bytes in, bytes out.** A file must be valid UTF-8, with or without a byte-order mark; anything else is refused for reading and editing alike (the server would be sent text that is not what is on disk). The mark, if present, is kept and is not sent to the server. Everything outside the replaced lines is copied byte for byte: this is a test (the diff of an edit is only the lines of the edit).
- **Line endings.** The file's ending is whichever of CRLF and LF it has more of (LF if it has none). The agent's `text` is converted to it; the rest of the file is not touched, even if it mixes endings. A lone CR is treated as a line end when counting lines, as LSP defines (3.17 §Text Documents: `\n`, `\r\n` and `\r`). The file keeps or keeps lacking its final newline. **Source:** S `CHANGELOG.md:662-669`, `:549-554`, `:93-95`, `:1158` are six separate fixes around line ends and end of file; Serena writes with a newline style from project configuration (S `code_editor.py:31`, `:97`), which rewrites nothing else only if the configuration matches the file.
- **Indentation is re-based, never re-formatted.** If every non-blank line of `text` begins with the leading whitespace of its first line, that prefix is replaced on every line with the leading whitespace of the symbol's first line; relative indentation is kept. So a method pasted at column 0, or at any uniform depth, lands at the method's depth. If some line is indented less than the first (a multi-line string literal with content at column 0, in any of the four languages), `text` is written exactly as given. The result line says which happened. **Source:** S `CHANGELOG.md:1135-1136`, `:1157` (Serena removed its "minimal indentation" logic "because LLMs did not understand it"); a fixed rule that needs no cooperation from the model replaces it. **Rejected:** running a formatter.
- **Blank lines.** `replace_symbol` keeps the blank lines around the symbol as they were. `insert` adds the lines as given and, when the anchor symbol spans more than one line, makes sure one blank line separates it from the inserted lines. Nothing else is added or removed. **Source:** S `code_editor.py:146-213`, `CHANGELOG.md:1158-1160`.
- **Atomic replace.** The new bytes go to a temporary file in the same directory (`.<name>.tocapu-<pid>-<n>.tmp`), are flushed to the device (`File::sync_all`), get the original's permission bits (Unix mode; the read-only attribute on Windows means the edit is refused), and are renamed over the original. A symbolic link is resolved first and its target is replaced, so the link survives (and the target must itself be inside an allowed root, §6). A crash leaves either the old file or the new one, and at worst a stray `.tmp`; any of ours found in a directory is removed at the next write there. **Source:** S `src/serena/util/file_system.py:22-60` and `CHANGELOG.md:171-176` (Serena wrote with truncate-then-write until v2.0.0).
- **Windows.** `std::fs::rename` replaces an existing file on Windows, and fails while another process holds the destination open without permitting deletion: an editor saving, a virus scanner, the language server reading (error 5 or 32; **not verified** here, §11). The rename is tried again for up to 2 s *(tune)* with growing pauses (S `file_system.py:74-82` does the same); then the edit is refused, the temporary file is removed, and the original is untouched. Two consequences are stated and not worked around: the new file takes the access list its directory gives new files, and a second hard link to the old file keeps the old content.
- **Rejected:** editing in place; a backup file next to every edit (the repository's version control is the undo; the tool leaves no files behind).

### 3.5 Telling the language server

The daemon is the server's editor. For each server it keeps a table of documents: path, version, hash of the bytes last sent, and the file's size and modification time when they were read.

- **Before any request that names a file:** read it; if it is not open, `textDocument/didOpen` (version 1, the full text, the right `languageId`: `typescriptreact` and `javascriptreact` for `.tsx` and `.jsx`, S `CHANGELOG.md:225-231`); if it is open and its hash differs from what was sent, `textDocument/didChange` with the next version and the full text. **Source:** S `ls.py:125-166` and `CHANGELOG.md:488-492` (open files went stale), `:486-487`; version numbers must grow or rust-analyzer and pyright confuse old and new diagnostics (S `ls.py:149-153`).
- **Full text in `didChange`, not ranges.** One code path, no offset arithmetic to get wrong; a server that advertises incremental sync must still accept a change without a range (LSP 3.17 §`TextDocumentContentChangeEvent`). Serena sends a delete and an insert as two range changes (S `ls.py:1474-1550`, `:3265-3282`). *(tune: if a profile shows large files hurting, send one range.)*
- **After a write:** `didChange` for the file (it is open by then), then `textDocument/didSave` (rust-analyzer starts `cargo check` on save; S `rust_analyzer.py:705-716`). Intelephense declares no save support and takes `didSave` all the same; told of a save it diagnoses at once (§4.6), so for PHP `didSave` is sent for every file whose diagnostics are waited for: after the `didChange`s of an edit, and in a rename once for the declaring file after all the files' `didChange`s, since Intelephense then diagnoses every open document.
- **Documents stay open**, at most 64 per server, the least recently used closed with `didClose`. **Source:** tsserver keeps a project loaded only while one of its files is open, and `workspace/symbol` fails with "No Project." when none is (probe). Serena opens and closes around each request (S `ls.py:1443-1449`).
- **Files changed by others** (the agent's own Edit tool, another session, `git checkout`, a build): open documents are checked before every cross-file request (`references`, `rename`, a `find_symbol` search): size and modification time of each, and a `didChange` for any that differ. For closed files it depends on the server, and was probed:

  | Server | Sees a change to a closed file by itself | What the daemon does |
  |---|---|---|
  | rust-analyzer | yes with `files.watcher: "server"`; no with `"client"` | sets `"client"` and makes the same walk as for gopls: `.rs`, `Cargo.toml`, `Cargo.lock`, `rust-analyzer.toml`, in the root and in the folders that the server registers (path dependencies and members outside the root, the output of build scripts), without hidden folders and without cargo's target folders (they hold a `CACHEDIR.TAG`, or are named `target` beside a `Cargo.toml`) and Python's environments; links to folders are followed, but not from a folder that was reached by a link, and beside a `Cargo.toml`, where Bazel and Nix put links to their output, only `src`, `tests`, `benches` and `examples`. **Rejected:** `"server"`: on macOS rust-analyzer 1.100 then makes a new FSEvents stream for every path it watches, and loading took about 110 s in one repository, 4 s with `"client"`; and a change was seen only within 2.5 s. The server reads a reported file in a thread of its own: a request sent right behind the message got the old answer 37 times of 40 (**probe**). So the call waits until `rust-analyzer/viewFileText` has the new text of every file reported (one that was written again with the same text says nothing about the others; 2 to 20 ms for one file; given up when for 3 s no file was read and the server answers), and then until the server is quiescent, which it no longer is by then if a manifest changed or a file is new or gone (0.5 to 1 s, **probe**). Not reported: `.md` files, which the server registers too, for documentation only |
  | typescript-language-server | yes | nothing |
  | gopls | no; it registers for `workspace/didChangeWatchedFiles` | before a request, walks the root (without hidden, `vendor`, `node_modules`, `venv` and `__pycache__` directories), compares size and modification time of `.go`, `go.mod`, `go.sum`, `go.work` with the last walk, and sends `workspace/didChangeWatchedFiles` for the differences. gopls 0.25 sets that message aside for a moment (0.1 s, **probe**), so a `didSave` of an open file follows, or a `didOpen` and `didClose` if none is open: an editor's event makes it take the changes in first (**source**: `didModifyFiles` in its `internal/server/text_synchronization.go`). It does not look for a package in a folder that had none (**probe**: missing after 4 s; there about 1 s after a `didOpen` of its file). So after a new `.go` file the project's folder is taken out and put in again in one `workspace/didChangeWorkspaceFolders`: gopls loads it anew and the next request waits for that (0.1 s; 1.4 s with 1,500 packages, **probe**). **Rejected:** opening a file of each new folder: only 64 stay open, and a file excluded by its build tags never loads |
  | basedpyright | a changed file yes, a new file no (**probe**) | the same walk for `.py`, `.pyi`, `pyproject.toml`, `pyrightconfig.json`; after a new or deleted file it waits, 3 s at most, for the line "Found N source files", which it logs when its list is new (0.1 s; 0.2 s with 2,000 files, **probe**) |
  | Intelephense | no; it handles `workspace/didChangeWatchedFiles` (created, changed and deleted, **probe**), except for a document tocapu has open, which it takes from the text sent | before `references`, `rename` and a `find_symbol` search, the same walk for `.php` files (`vendor` is walked too: Intelephense indexes it), compares modification time and length with the snapshot taken when the server started (then with the last walk), sends `workspace/didChangeWatchedFiles` for the differences and waits for the index run it starts (§4.6); an open document that changed gets its `didChange`, then a `documentSymbol` request, since Intelephense re-reads a changed document's symbols only for an outline or a diagnosis (**probe**: 0 references after a `git checkout` otherwise) |
  | sourcekit-lsp | no | the same walk and notification for `.swift` (§4.5); after a deletion the server is told the same way |
  | bash-language-server | no, and it takes no `workspace/didChangeWatchedFiles` (5.6, **probe**) | the same walk for `.sh` and `.bash`; a created or changed file is opened to the server (it analyses what is opened to it), and after a deletion the server is stopped and started again before the request, since it forgets no file it parsed |
  | Dart analysis server | yes: created, changed and deleted files were seen at the next call (**probe**) | nothing |

  **Source:** S `src/serena/ls_manager.py:290-388` and `CHANGELOG.md:564-567` (the same walk-and-compare, for every server; a created file is also opened and closed once because pyright did not pick it up otherwise, `ls_manager.py:369-386`). The first walk is made before the server starts. No walk is skipped: an agent edits a file and calls `rename` within a second. **Rejected for v1:** an operating-system file watcher (FSEvents and `ReadDirectoryChangesW` through hand-written bindings, or the `notify` crate, §5): the walk takes milliseconds, and an event can come later than the call that needs it.

### 3.6 Diagnostics after an edit

`replace_symbol`, `insert` and `rename` end by reporting the **errors that were not there before the edit**, for the files they changed, and the count of warnings. "Before" is taken explicitly, immediately before the write, by the same mechanism as "after" and inside the same wait; without it, the first edit in a file would report every old error as new. Errors are compared as multisets of (severity, code, message): the line may have moved. If "before" could not be had in time, or the server has not reached the second readiness level of §1.5, the result says "diagnostics skipped" and why; it never lists errors it cannot tell from old ones.

How "after" is obtained depends on the server, and the wait is bounded:

| Server | Mechanism | Wait *(tune)* | Observed |
|---|---|---|---|
| rust-analyzer | `textDocument/diagnostic` (pull) for the new version | up to 4 s | type error 3.05 s the first time, syntax errors 0.02 s; no `cargo check` needed |
| gopls | `publishDiagnostics` whose `version` is the version just sent | up to 2 s | under a second |
| typescript-language-server | `publishDiagnostics` carries no version and comes in up to three pushes: take what has arrived when 1 s passes with no new push | up to 3 s | pushes at 0.4, 1.2 and 1.3 s after the change |
| pyright | `textDocument/diagnostic` (pull), which these servers offer only to a client that declares dynamic registration for it; else a push that carries the version | up to 3 s | not probed |
| Intelephense | run on save (§4.6): the push after the `didSave` that follows the text; a file whose text was not sent is answered from the push that followed its last text when no text, file change or symbol re-read came after it, and is told of a save otherwise (its text again, unchanged, then the save) | up to 6 s, no quiet | 7 to 90 ms after `didSave`; by default (a push 1 s after the change, 2 s for the other open files) a rename of 3 files took 8 to 12 s, with the daemon cold now 1.4 to 2.3 s and warm 0.14 s; a re-diagnosis of one clean file 0.1 s |

- If the wait runs out, the result says "diagnostics not ready" and the agent can call `diagnostics`. The edit is never rolled back because of an error: a half-finished refactoring is expected to be red.
- rust-analyzer's own diagnostics come without the compiler; `cargo check` results (borrow checker, most lints) arrive seconds to minutes after `didSave` and are not waited for. The output says which it is ("rust-analyzer; cargo check not waited for"). `diagnostics` returns the latest of both and says whether a check is still running.
- **Source for doing it at all:** the owner's list, and his rule file's "then `get_diagnostics_for_file`" after every Serena edit, which is a second call. **Counter-source:** Serena has the same feature and ships it switched off: "individual edits often intentionally introduce diagnostics … that are then resolved in subsequent edits" (S `src/serena/tools/tools_base.py:438-444`). That is why only new *errors* are listed, in at most ten lines, and why §8.4 measures whether agents act on them. **Rejected:** blocking or reverting an edit that introduces errors; listing warnings and hints after every edit.
- Pushed diagnostics are stored under a canonical URI, because the three servers spell the same Windows path three ways (`file:///c:/…`, `file:///C:/…`, `file:///c%3A/…`: probe; S `ls.py:726-753`, `typescript_language_server.py:624-632`).

### 3.7 Rename

1. Find the symbol (§2.2), require the server to be fully loaded (§1.5: a rename asked too early returns a partial edit with no error, probe), bring every open document in line with the disk and run the walk of §3.5.
2. `textDocument/prepareRename` at the symbol's name, where the server offers it; a refusal is passed on in the server's words.
3. `textDocument/rename`. The client capabilities say `workspaceEdit.documentChanges: true`, no `resourceOperations` and `failureHandling: "abort"`, so a conforming server sends text edits only (LSP 3.17 §WorkspaceEdit). Both forms are accepted: typescript-language-server answered with `changes` although `documentChanges` was offered (probe).
4. **Check that the server analysed what is on disk.** A server may have an older copy of a file it does not have open: rust-analyzer and tsserver notice a change on disk only after 1.5 to 2.5 s (**probe**), and an edit computed from old text would be applied at wrong offsets. So for every edit that replaces text, the bytes on disk under its range must be the symbol's old name. If any is not, every file of the edit is opened (`didOpen` with the disk's text), `rename` is asked again, once; a second mismatch is refused.
5. **Check the whole edit before touching anything.** Refused if: it contains a create, rename or delete of a file; a file is outside the session's allowed roots (§6) or inside a dependency or build directory (`node_modules`, `target`, `vendor`, `.venv`, `site-packages`, the Cargo registry, `GOMODCACHE`); a versioned edit names a version other than the one the daemon sent; two edits in a file overlap; a position is outside its file; a file is not valid UTF-8 or is read-only.
6. Compute every file's new bytes in memory, write all the temporary files, then rename them into place one by one, each after check (a) of §3.3. If a rename fails partway, the files already replaced are restored from the bytes held in memory and the answer says exactly which state each file is in.
7. Tell the server (§3.5), collect diagnostics for the changed files (§3.6, errors only, at most ten lines in total): the state before the writes and the one after, for at most 20 files, the declaring file and the headers first; the files are opened together and then waited for one after the other (for Intelephense the server reads the symbols of every changed file first and one `didSave` diagnoses them all, §4.6). Both waits together take at most 10 s (`DIAGNOSTICS_BUDGET`); a file whose state was not had by then is not claimed clean: the answer says "no new errors in N files" and "diagnostics of M files were not checked (the 10 s for diagnostics ran out): …", and the files beyond the 20 apart ("a rename checks at most 20 files"), or only the not-checked lines when none was checked. The scan for the old name (step 9) runs on its own thread meanwhile and reads the files as written. The writes are complete either way. (Measured, §11: a constant with 194 edits in 45 files ran to the 60 s deadline and said "diagnostics skipped"; with the bound 11.5 s, 2 files checked, 43 named; with Intelephense told to run on save 1.5 s with the daemon cold, 20 files checked, 25 named.)
8. **A server that offers no rename** (`renameProvider: false`, as the free Intelephense says it; §4.6). The edit is built from `textDocument/references` with `includeDeclaration: true`, one edit per location, and goes through steps 5 to 7 unchanged. Before a request is made, the new name is checked as the language spells it: for PHP an identifier that is not a reserved word, not `__…`, not the old name in another case, and not already the name of a symbol in the same scope (the siblings in the outline, then `workspace/symbol` for the same container); a method is also checked against the classes above and below it, through the references of each class's name, and refused when an override or an implementation elsewhere would keep the old name. Every range must end in exactly the old name, after a namespace prefix (`\App\Foo`: the last segment alone is replaced) or a `$` (`$foo` declared, `->foo` used); a range with other text, an alias of `use X as Y` or another spelling, is left alone and listed. If the declaration is not among the locations, nothing is written: an index that misses the declaration may miss a use as well. The answer says the edit was built from references. A class, interface, trait or enum whose file carries its name is renamed with its file (below).

**A PHP class-like's file follows the class.** When the stem of the declaring file is exactly the old name (`Old.php`, whatever the extension), the file becomes `New.php` in the same folder, as part of the same all-or-nothing operation: the checks come first, then the text edits of step 6, then one plain rename of the file (the mode is kept; no git, no index). Refused, writing nothing, when a file of the new name exists already, whatever its case (compared as macOS and Windows see names: `Old.php` → `old.php` alone is a case rename and goes through), or when the folder is read-only; a rename of the file that fails after the texts were written puts them back and says so. A file whose stem is not the old name stays, and the answer says so; one that declares other top-level class-likes too is renamed all the same and names them. The answer has a line `file: src/…/Old.php → src/…/New.php`. The server is told in this order: `didClose` of the old URI (its empty "clear" push is dropped, the path is gone), `workspace/didChangeWatchedFiles` with the old file deleted and the new one created (one index run, "2 files indexed" in 0.2 s, **probe**), the wait for the index (§4.6), then `didOpen` of the new path when the old document was open, which brings no push; the `didSave` of step 7 diagnoses it like any other file (78 items 40 ms later, **probe**). The session's "already read" state (§3.3 b) moves to the new path, so `replace_symbol`, `references` and a rename back work at once through the new file. Lines that hold the old file name as text, a `require`/`include`, YAML, XML or the `classmap` of `composer.json`, are not changed and are listed (step 9). Measured, §11.

9. **Look for the old name afterwards, for every language.** Below the session root (the whole project, not only the server root; no depth limit, build and dependency folders skipped) the language's files are read for the old name as a whole word; for PHP also `.yml`, `.yaml`, `.xml`, `.twig` and `.neon`, without case as PHP spells names. What is left is reported: "old name still in N lines (comments, strings, or uses the server did not see)" with up to ten `file:line` and the count of the rest, else "no line that was searched still holds the old name as a whole word". What was not searched is named beside it ("not searched: …": folders skipped by name, links, files too large or not UTF-8). `var` and `cache` are skipped only beside a `composer.json`, a Python environment by its `pyvenv.cfg`. A rename answer never says that nothing is left (Swift on a project without a package: 2 comment lines after a 46-edit rename, **probe**).

**After a PHP rename of a method, property or class constant**, the same walk looks first for uses the server did not edit, in PHP code that is not a comment: `->old`, `?->old` and `::old`, followed by `(` for a method (names compared as PHP spells them, so case-insensitively), and for a method also the string form `'old'` in a callable (`[$x, 'old']`, `call_user_func([$this, 'old'])`); a property is `->old` without `$` or `::old` with it, a constant `::old` without `$` and without `(`. Every such line is asked of the server through `textDocument/definition` at the name (the file opened when needed; at most 120 lines and 4 s), and a line whose definition resolves to another class's member is left out: the type was known after all. What remains stands first in the answer, "possible uses left, the type is unknown (N lines, not edited):" with up to 20 `file:line` and the line's text, then "and M more"; then the lines that still hold the old file name of a renamed class-like ("`Old.php` is still written in N lines (require, include, classmap, YAML, XML; not changed)", up to ten, counted as the comments and strings below are when more remain); then the comments and strings. A definition that resolves to nothing (a class of a dependency that is not installed, an untyped parameter) leaves the line in the list, which is what "the type is unknown" says.

- **What v1 does not rename:** files and modules (`workspace/willRenameFiles`; pyrefly answered it with `null` and still misses relative imports, S `CHANGELOG.md:267-269`), with the one exception of a PHP class-like's file (step 8), and anything the server refuses.
- **Reported, not judged:** gopls also edits the name inside the doc comment (probe). A rename that makes two names collide is caught by gopls and often not by the others; the new errors after the rename are what the agent sees.
- **Source:** S `code_editor.py:376-443` applies the operations one after another as they come, with no check of where the files are and no way back after a failure in the middle; S `ls.py:3239-3263` sends `rename` without `prepareRename`.

### 3.8 Refused, not guessed

Each of these changes nothing and says so in one or two sentences.

| Situation | Answer |
|---|---|
| Name path matches no symbol | the closest names in that file, or "no such file" |
| Name path matches several | the candidates with lines; "repeat with `line`" |
| Symbol shares its line with other code | "edit this one as text" |
| `replace_symbol` on text this session has not seen, or that changed | the current text |
| File changed twice while the call ran | "the file is being changed by something else" |
| File is not UTF-8, is read-only, is locked, or is outside the allowed roots | which one |
| The server's ranges do not fit the file | "the language server and the file disagree"; if it persists, `tocapu restart` |
| The server is not loaded yet when the deadline comes | what it is doing and for how long; "call again" (§1.5) |
| No language server for this file type, or it is not installed | the command that installs it (§4) |
| Rename touches a file it must not, or contains file operations | the list of offending files |
| PHP: the file of a renamed class-like would get the name of a file that exists, whatever its case | "the file would be renamed to …, which exists already; nothing was changed" |
| PHP: the folder of that file is read-only | "the file would be renamed, but the folder … is read-only; nothing was changed" |
| A write, or the file's rename, fails after other files were written | which file and why; "restored: …" names what is back, a moved file under its old name; "could not restore: …" what is not |
| A server without rename: the new name is not an identifier of the language, is a reserved word, or is taken in the same scope | which one, and where it is taken |
| A server without rename: the declaration is not among the references, or a method's override in another class is not | "nothing was changed", with the class and line of the override |
| Server crashed during the call | "restarted; call again"; for a write, whether the file was already replaced |

---

## 4. Languages

### 4.0 What the client does for every server

The daemon is an LSP client. This is the part every language shares; a new language is a row in a table plus its quirks, not new machinery.

- **Transport.** The server's standard input and output, messages framed by `Content-Length` (LSP §headerPart). One thread reads each server and hands answers to the waiting calls by request id; notifications go to that server's state (progress, status, diagnostics).
- **Requests the server sends to us must all be answered** (LSP §requestMessage), or the server waits:

  | Request | Answer |
  |---|---|
  | `workspace/configuration` | one entry per item asked: the settings of §4.1 to §4.4 for the sections we know, `null` for the rest |
  | `client/registerCapability`, `client/unregisterCapability` | `null`; a registration for `workspace/didChangeWatchedFiles` is remembered (§3.5) |
  | `window/workDoneProgress/create` | `null` |
  | `workspace/applyEdit` | `{"applied": false}`: no server edits files through us uninvited |
  | `window/showMessageRequest` | `null` (no choice made) |
  | `workspace/workspaceFolders` | the server root |
  | anything ending in `/refresh` | `null` |
  | anything else | error `-32601` |

  **Source:** S `src/solidlsp/ls_process.py:441-463` (answers unknown requests with MethodNotFound); S `vts_language_server.py:191-193`; pyright does not serve a workspace until its `workspace/configuration` request is answered (**source**, `languageServerBase.ts`; an inference from the code, **not verified** by running).
- **Capabilities we declare** are only what is implemented: hierarchical document symbols; `workspaceEdit.documentChanges` without `resourceOperations`, `failureHandling: "abort"`; `rename.prepareSupport`; `publishDiagnostics.versionSupport`; `textDocument.diagnostic` with `dynamicRegistration`; `window.workDoneProgress`; `workspace.configuration`; `workspace.didChangeWatchedFiles.dynamicRegistration`; `general.positionEncodings: ["utf-8", "utf-16"]`; `general.staleRequestSupport` naming the requests retried below; `experimental.serverStatusNotification`. Not declared: `linkSupport` (plain `Location` answers), `workspace.symbol.resolveSupport` (full locations), anything about completion, hover, code actions or formatting. **Source:** S `rust_analyzer.py:765-768` (a capability check that was stricter than the server crashed the start): the client never requires a capability it can work without; a missing one turns off the tool that needs it, with a message.
- **Positions.** Inside the daemon a position is a byte offset into the file's bytes. At the boundary it is converted to the encoding the server chose in its `initialize` answer: rust-analyzer takes UTF-8 when offered (**probe**), every other server in the first version uses UTF-16 only (**probe** for gopls and typescript-language-server; **source** for pyright). The conversion is one function with one test file that contains `é` and `𝄞` before the symbol on the line (the **probe** used exactly that to confirm UTF-16 in typescript-language-server). Serena offers UTF-16 only (S `rust_analyzer.py:465`).
- **URIs.** We send `file:///C:/…` with other characters percent-encoded. What comes back is spelled three ways for one Windows path: `file:///c:/…` (rust-analyzer), `file:///C:/…` (gopls), `file:///c%3A/…` (typescript-language-server) (**probe**; LSP §uri says neither side may assume the other's form). Every incoming URI is decoded to a path and made canonical before it is compared or used as a key.
- **Retries.** A `ContentModified` answer (`-32801`) to `documentSymbol`, `workspace/symbol`, `references`, `prepareRename`, `rename` or `diagnostic` is retried up to 3 times, 0.2 s apart (the numbers are S `ls_process.py:46-55`; Serena retries only the methods a server lists, `CHANGELOG.md:603-607`); `ServerCancelled` (`-32802`) on a diagnostics pull likewise. A `null` answer of rust-analyzer to `documentSymbol` is asked for again every 0.2 s until the server is quiescent or the call's deadline comes (then: "still loading; call again"): it answers so for every file until it has read the project's folders; a file without symbols gets `[]`. Nothing else is retried inside a call.
- **Locating a server.** In order: the path in `~/.tocapu/config`; the language's known places (below); `PATH`. Nothing is ever downloaded. A missing server makes its tools answer with the command that installs it, and `tocapu doctor` lists all four with versions.
  - **Decision: no automatic installation of language servers.** **Source:** Serena downloads servers and runtimes into `~/.serena/language_servers` (on this PC: a private Node package with typescript-language-server 5.1.3 and TypeScript 5.9.3) and its changelog has a long run of download, checksum, proxy and version-pin fixes; S `CHANGELOG.md:1066` is Serena itself moving rust-analyzer from "bundled" to "the one rustup installed" because the bundled one went out of date. A tool that fetches and runs code is also the largest thing a security review of it would find (§6). **Rejected:** bundling servers in the release (four servers for two platforms, out of date the day after); installing on first use.
  - **The environment problem.** The daemon is started by whichever session comes first, and Codex and Vibe pass MCP servers a filtered environment; on macOS an agent started from the Dock has no shell `PATH` at all. So `tocapu install` and `tocapu doctor --write`, which a person runs in a terminal, resolve each server to an absolute path and write it, and the `PATH` they saw, into `config`; the daemon starts servers with that `PATH`. On Windows a daemon started through WMI gets the user's stored environment, not the agent's. **Not verified** on macOS.

### 4.1 Rust: rust-analyzer

| | |
|---|---|
| Server | rust-analyzer, the one that belongs to the project's toolchain |
| Located | first `rustup show active-toolchain` in the server root: if the answer is a path (`path = …` in a `rust-toolchain.toml`) inside the project, nothing is started, whatever analyzer `config` names, because each would run the `cargo` and `rustc` of that toolchain; `rust.use_project_toolchain = true` allows it. Inside means below the server root, the session's folder, the repository or the folder of the toolchain file; a folder that holds the user's home (dotfiles in git) does not count. Then `rustup which rust-analyzer` run in the server root with `RUSTUP_AUTO_INSTALL=0` (it gives the real binary of the project's toolchain, so no proxy process stays in between; the variable keeps rustup from downloading a toolchain that the project's `rust-toolchain.toml` names: **not verified** that the installed rustup honours it), then `~/.cargo/bin/rust-analyzer`, then `PATH`. **Source:** S `rust_analyzer.py:68-139` |
| Install hint | `rustup component add rust-analyzer` |
| Probed | 1.100.0 from rustup, Windows 11 |

- **Settings sent** (`initializationOptions`): `files.watcher: "client"` (it does not see a file changed on disk until told, §3.5; Serena sets it too, S `rust_analyzer.py:604`, and polls the tree itself); `workspace.symbol.search.kind: "all_symbols"` (the default is types only: **docs** https://rust-analyzer.github.io/book/configuration.html); `checkOnSave: true`; `cargo.buildScripts.enable` and `procMacro.enable` at their defaults (true), with one configuration key to turn both off (§6); `cachePriming.enable: false` (S `rust_analyzer.py:515-518` and `CHANGELOG.md:502`: less memory and less work at start, and the calls we make do not need it). *(tune: §8.2 measures the first `references` with priming on and off.)*
- **Readiness:** `experimental/serverStatus`, as in §1.5. An outline is served before that.
- **Ranges** (**probe**): the range of an item includes its doc comments, attributes, `pub`, and the final `;` of a `const`, `static`, `type` or a trait method without body. A struct field or enum variant excludes its `,`. Impl blocks are symbols named `impl Foo` and `impl Greet for Foo`. This is the server whose ranges need least correction (§3.2).
- **Diagnostics:** two sources. rust-analyzer's own are pulled (`textDocument/diagnostic`), need no build, and answered a type error in 3.05 s the first time and a syntax error in 0.02 s (**probe**). `cargo check` results are pushed after `didSave`, later. §3.6 says how each is reported.
- **Rename:** `documentChanges` with versions (**probe**).
- **Not in the first version:** renaming a module's file (the server offers `workspace/willRenameFiles`); macro-generated symbols (they have no place in a file to edit; reading them works as far as the server reports them); `cargo.targetDir` set apart from the user's own build (a separate directory avoids the two waiting on one lock and costs a second full build on disk; off, **Open** only if §8 shows the lock hurting).

### 4.2 TypeScript and JavaScript: typescript-language-server

| | |
|---|---|
| Server | typescript-language-server, with the TypeScript installed next to it |
| Located | the global npm package: its directory from the `config`, else found from `npm root -g` by `doctor`. It is started as `node <package>/<bin from package.json>` `--stdio`, never through the `.cmd` file npm creates on Windows (Rust starts a `.cmd` through `cmd.exe`, with its quoting rules: **docs** https://doc.rust-lang.org/std/process/struct.Command.html#method.new) |
| Install hint | `npm install -g typescript-language-server typescript@6` |
| Probed | 5.1.3 with TypeScript 5.9.3 (the copy Serena installed), Node 22.22.2, Windows 11. The current release is 6.1.0 (**not verified** against it) |
| Files | `.ts` `.tsx` `.mts` `.cts` `.js` `.jsx` `.mjs` `.cjs`; `languageId` `typescriptreact` and `javascriptreact` for `.tsx` and `.jsx` (S `CHANGELOG.md:225-231`: with the wrong id, JSX ranges were cut short) |

- **Settings sent:** `tsserver.useSyntaxServer: "never"` (the **probe**'s main finding: with the default, a `references` or `rename` sent right after `didOpen` is answered by a second, syntax-only tsserver or before the project is loaded, and comes back empty or partial; with `"never"` the request waits for the project and is complete. It costs the syntax server's instant answers while loading, which an agent does not need); `disableAutomaticTypingAcquisition: true` (no downloads: S `typescript_language_server.py:410-417`); `tsserver.path` set to the TypeScript next to the server (next point).
- **Decision: the project's own `node_modules/typescript` is not used unless the user says so.** By default typescript-language-server loads `tsserver.js` from the project, which executes JavaScript the repository supplies the moment a file is opened. `typescript.use_project = true` in `config` allows it. **Source:** S `CHANGELOG.md:29-33`, S `typescript_language_server.py:379-405`.
- **Readiness:** as in §1.5. The `$/progress` for "Initializing JS/TS language features" is still watched, for one purpose: tsserver dying while loading ends the progress like a normal finish (S `CHANGELOG.md:350-354`, S `typescript_language_server.py:91-103`), so an end of progress together with the crash line in `window/logMessage` is treated as a crash.
- **Ranges** (**probe**): symbols arrive in alphabetical order, not file order (the outline is sorted by line before printing). `export function`, `export default class`, `export interface`, `export type`, `export enum` include `export` and exclude the JSDoc block. `export const f = () => {…};` is reported as `f = () => {…}`. `const a = 1, b = 2;` is two symbols in one statement. Overloads are several symbols with one name.
- **Diagnostics:** pushed only, without a version, in up to three waves (**probe**); §3.6.
- **Rename:** the `changes` form, URIs with `%3A` (**probe**).
- **Not in the first version:** Vue, Svelte, Angular templates (Serena runs companion servers for them); Deno; renaming files.
- **Open** (row 8): TypeScript 7 ships its own native language server (`tsc --lsp --stdio`, a Go executable, no Node; **source** `microsoft/TypeScript` `tsc/cmd/tsc/lsp.go`). It negotiates UTF-8 and offers pulled diagnostics, which would remove this server's two worst quirks, and a project that has moved to TypeScript 7 has no `tsserver.js` for typescript-language-server to load. Its ranges, rename form and readiness are **not verified**. Step 3 of §9 runs the same probe against it; the first version ships whichever passes the suite of §8.3, and the client code is the same either way.

### 4.3 Go: gopls

| | |
|---|---|
| Server | gopls |
| Located | `$GOBIN`, `$GOPATH/bin`, `~/go/bin`, then `PATH`. The `go` command must be found too: gopls runs it. **Source:** S `gopls.py:111` starts plain `gopls` from `PATH` |
| Install hint | `go install golang.org/x/tools/gopls@latest` |
| Probed | v0.23.0 with Go 1.26.1, Windows 11. Current: v0.25.0, which needs Go 1.27 (**not verified** against it) |

- **Settings sent** (as the answer to `workspace/configuration`, section `gopls`, and in `initializationOptions`): `symbolScope: "workspace"` (the default also searches dependencies and the standard library, and a search returns at most 100 symbols: **source** `gopls/internal/golang/workspace_symbol.go`); `directoryFilters: ["-**/node_modules"]` (its default).
- **Readiness:** none needed; requests wait for the package load (**probe**).
- **Ranges** (**probe**): `func` starts at the keyword. A single `type X …`, `var x …`, `const x …` starts at the identifier, so the keyword must be taken from the text (§3.2; S `CHANGELOG.md:577-581`). Members of a grouped `const ( … )` start at their identifier on their own line and are editable one by one. Doc comments are never in the range. Methods are top-level symbols named `(*Server).Start`; they are given the name path `Server/Start` (§2.2).
- **Diagnostics:** pushed with the document's version, in under a second (**probe**). gopls publishes only when the set changed (**source** `gopls/internal/server/diagnostics.go`), so "no push for this version within the wait" means "same as before", not "unknown". gopls also has `pullDiagnostics: true`; whether it is better than this is measured in step 3, and push is the default because it was probed.
- **External changes:** gopls asks the client to watch files and does not look itself (**probe**): the walk of §3.5.
- **Rename:** `documentChanges` with versions; it also renames the identifier inside the doc comment (**probe**).
- **Not in the first version:** renaming a package (it moves directories); build tags other than the defaults (gopls analyses a file under one build configuration; a symbol in a `_linux.go` file is found from Windows, its cross-file references may be incomplete, **not verified**); `GOTOOLCHAIN` handling (a `go.mod` asking for a newer Go makes the `go` command download it; that is the Go toolchain's behaviour, stated in §6).

### 4.4 Python: basedpyright, or pyright

Neither is installed on the owner's PC, and installing one was outside this session's permission. **Everything in this subsection is from the servers' source and documentation, not from a probe**; it is the first thing step 3 of §9 has to check, with the same script that produced Appendix B.

| | |
|---|---|
| Server | basedpyright if present, else pyright. They are one code base; the client treats them alike |
| Located | `basedpyright-langserver` or `pyright-langserver` on `PATH` and in the uv and pipx tool directories; an npm-installed pyright is started through `node`, as in §4.2 |
| Install hint | `uv tool install basedpyright` (it brings its own Node, so nothing else is needed), or `npm install -g pyright` |

- **Why basedpyright first** (**Open**, row 7): the PyPI package is self-contained, which matters on a machine with no Node; it answers `workspace/willRenameFiles`; Zed ships it as its default. Its type checking defaults are stricter (`recommended`), so it reports more warnings; after an edit only errors are listed (§3.6), which keeps that out of the agent's way.
- **Settings sent**, as answers to `workspace/configuration` (sections `python`, `python.analysis`, `basedpyright`, `basedpyright.analysis`, `pyright`): `python.pythonPath` = this program; the rest is left to the server.
- **Decision: the project's interpreter is not run.** basedpyright learns the search path and the version by running the `python` of the project's `.venv` with two pieces of code (**source**: `fullAccessHost.ts` of basedpyright 1.40), and that file is whatever the repository holds. Both answers can be read from the environment: `pyvenv.cfg`, the `site-packages` folder and its `.pth` files (without their `import` lines, which are code). So the server gets the tocapu program as its interpreter (`python.rs`), which answers from the files, or, if there is no `.venv`, hands the call to the `python3` of the user's `PATH`. The same version and the same folders in the same order as the real interpreter for 7 of 8 environments (venv, uv; Python 3.9 to 3.15; macOS, **probe**); one with `include-system-site-packages` had an extra folder of Homebrew's. Not covered: packages of `pip install --user`. `python.use_project = true` runs the project's interpreter. **Rejected:** the folder as `extraPaths` with the user's own Python: the libraries would count as code of the project, and the version would be that of another Python.
- **Readiness:** the server is usable when it has had its `workspace/configuration` answers. Serena waits for the log line "Found N source files" because "pyright is unreliable" about progress (S `pyright_server.py:141-146`), with a timeout it raised from 5 s to 60 s (S `CHANGELOG.md:741`). Which signal is reliable is **not verified**; the candidate is the end of the first work-done progress, with the log line as the second.
- **Ranges** (**source** `symbolIndexer.ts`, `parser.ts`): a function or class range covers the whole definition including decorators and `async`, not comments above it. A module or class variable's range is its name only: such a symbol can be found and its references listed, and `replace_symbol` on it is refused as "shares its line" unless the assignment is one whole line, in which case the line is the symbol text (a rule for step 3 to confirm against real files). Overloads appear once.
- **Diagnostics:** pulled (`textDocument/diagnostic`), which these servers register only for a client that declares dynamic registration for it; else pushed with a version.
- **External changes:** it registers file watchers with the client: the walk of §3.5. Serena also opens and closes a newly created file once so that pyright notices it (S `src/serena/ls_manager.py:369-386`).
- **Rename:** `documentChanges` with `version: null` ("the file on disk is the master", LSP §textDocumentEdit); accepted when the daemon's document for that file equals the disk, which §3.7 step 1 has made true.
- **Not in the first version:** notebooks; stub generation; renaming modules.
- **Looked at and left for later:** ty (Astral; 1.0 on 2026-12-01) and pyrefly (Meta) are native binaries, far lighter than a Node server, and both advertise the requests used here. Two weeks after a first stable release is too early to make one the default unseen; S `CHANGELOG.md:267-269` records pyrefly answering a rename request with `null` one version earlier. Step 3 probes ty; if it passes the suite it becomes the recommendation.

### 4.5 A language that is not one of the four

The tool answers: "no language server is configured for `.xyz` files". Adding a language is: a row (extensions, markers, command, settings), the widening rules of §3.2 if its ranges need any, fixtures, and a run of the suite. There is no user-defined server command in the first version: the command a daemon runs is the most sensitive thing it has, and the first version keeps that list in the binary (§6).

**Swift without a package (macOS).** sourcekit-lsp reads a Swift package, a `buildServer.json` or a `compile_commands.json`; an Xcode or XcodeGen project, or loose files, it compiles file by file, so cross-file answers are empty. For those tocapu makes the project itself: every `.swift` under the server root (§1.4; build output, dependencies and folders with their own `Package.swift` or project file skipped) is compiled in the module of its target (`src/xcode.rs`). Targets that share a file, or of which one uses the other, are one module, named after the app target, so that a declaration has one USR whoever uses it; targets with nothing in common are modules of their own; without targets all files are one module, named after the folder. A module whose targets have two files of one name (swiftc refuses that) or declare one name twice is built target by target; without targets, files of one name are told apart by their folders, up to 16 of them, beyond which `references` and `rename` are refused with the reason. What a target leaves out is not compiled with it: `includes`, `excludes` (globs with `*`, `?` and `**`; `[…]` and `{…}` are taken literally) and `buildPhase` of XcodeGen, and the exception sets of the synchronized folders of Xcode 16. A file that is only left out is in a module of its own, so it names nothing twice and is no user of the project's code; a file no target names at all is compiled with the app, as it may be new. A framework of the project is part of the app's module here, so its name is given an empty module, or `import Kit` were an error. Several projects can share a root (above); their targets are read together. A project file that names more than 1,000 targets or 32 MB of paths is taken as one without targets. The SDK is the simulator's when a source imports UIKit, else macOS's, with the deployment target and Swift version from the project file when they are there; this is looked at again when a file changed. A `compile_commands.json` whose every entry names the files of its target through one response file (named in full, the list made 126 MB for 1,000 files; now 0.2 MB for 251), and an index store built by `swiftc -index-store-path … -c -incremental -output-file-map … -j<half the cores> -continue-building-after-errors`, go into `<home>/swift/<hash of the root>/`, never into the project; sourcekit-lsp is started in that folder (measured: `compilationDatabase.searchPaths` with an absolute path did not work). The build runs on the server's start thread, so callers get "is starting" meanwhile (251 files: 38 s with `-j5`). Before `references` and `rename`, and after tocapu's own edits, the index is brought up to date. Where only bodies of functions or getters changed, which no other file sees (a hash of the text without them is kept per file; text that is not read with certainty counts as changed), the file alone is indexed again with `-index-file` (2.4 s with the wait for the import). Any other change goes through swiftc's incremental build, which also compiles the files that depend on it: a parameter more gives a function another USR, and callers left alone would name the old one, so `references` missed them and `rename` broke the code. Where files have errors (a missing third-party module is enough) swiftc cannot say what depends on them, and the module is built whole (28 s for the 251 files). An update runs on its own thread: a call whose deadline passes answers "being updated; call again", and the update goes on. `tocapu stop` ends a build and waits for its end, so no compiler outlives the daemon and a call that waits for the index does not hold up the stop. A file written during a build is no fault of the toolchain; the build is repeated. Added, removed and moved files rewrite the database, before `diagnostics` too, which needs no index. When the index cannot be built (no toolchain, no units written), both are refused with the reason and `symbols`, `find_symbol` and edits still work, as for Kotlin without a project model. A build server the project names (`buildServer.json` without asking, `.bsp` after a request for trust that tocapu declines) is started by sourcekit-lsp when it runs in the project and a file of that folder or below is opened (§6.4); in the index folder it finds none (measured). Such a project could be served from the index, but is refused all the same unless `swift.use_build_server = true`: the check of §6.4 goes first. Two facts measured with sourcekit-lsp 6.4.4: an entry that names its file alone makes the server type-check that file alone (every sibling type "not found", so diagnostics after a rename were wrong), and after a build the server imports the new units in the background (the first answer had 23 of 52 references), so tocapu waits until `workspace/symbol` stops growing before the first answer. A toolchain error such as a missing third-party module does not stop the index; the diagnostics of the open files then show it, as Xcode would.

### 4.6 PHP: Intelephense

| | |
|---|---|
| Server | Intelephense, the free npm package (the licensed one was not probed) |
| Located | `php_server = …` in `config`, else the `intelephense` package under the global npm roots; started as `node <package>/lib/intelephense.js --stdio`, with the `node` of an absolute entry of `PATH` (§6.3: nothing is taken from the project). The Dart analysis server (`dart_server`, else `dart` or the SDK behind `flutter` on `PATH`) and bash-language-server (`bash_server`, else its package under the global npm roots, through `node`) are found by the same rule |
| Install hint | `npm install -g intelephense` |
| Probed | 1.14.4, macOS, on a clone of a Symfony project of about 540 PHP files without its `vendor` |
| Files | `.php`; project marker `composer.json` |

- **Settings sent** (`initializationOptions`): `storagePath` and `globalStoragePath` under the tocapu home (`cache/intelephense`), where the server would else write to the temp directory and `~/intelephense`. The `intelephense` section of `workspace/configuration`, asked right after `initialized`, is answered with `diagnostics.run: "onSave"` (below).
- **Readiness:** `indexingStarted` and `indexingEnded` around each index run, tracked as a flag like clangd's background index (§1.5); references and rename wait for the end, with no quiet second after it (references asked at once after `indexingEnded` were complete: 5 in 3 files, **probe**). At the start the run comes only when a file changed since the index Intelephense stored: it logs "Searching … for files to index." for every folder and begins the run the moment that finds a file; nothing follows when the stored index covers all (that case waited the fixed 5 s before). So when no run has begun, the first cross-file request waits until half a second after the last such line (the search took 29 ms for 1,100 files, **probe**), or 5 s after the start without any. A file another program created, changed or deleted after the server started is not seen by it until told (**probe**: before, two files created after the start gave 0 matches and 0 references, and a deleted one stayed among the answers); the daemon tells it before a cross-file request (§3.5) and waits for the index run that starts, as for the first one (a changed file that is open starts none: Intelephense takes that from the text sent, and re-reads its symbols only when asked for the document's outline or when it diagnoses it, so the daemon asks for the outline after sending the change; **probe**: after a `git checkout` had restored three open files, `references` answered 0 before and 4 after). The first request after two files were created took 0.7 s (the index run), the one right after it 0.01 s, one after a deletion 0.2 s; a file Intelephense excludes starts no run, and the wait then ends after its 5 s.
- **Outline:** hierarchical, by namespace. A namespace is kind 3 (Module) and a trait is kind 2 (Module) as well, so both "module" and the class kinds count as class-like here. Variables and properties are named with their `$`.
- **Ranges** (**probe**): a `use Ns\Path\Name;` line is covered by the namespace-prefixed name without the leading `\`; `new \Full\Path\Name()` with it; code in the same namespace uses the bare name. A property or variable is `$name` at its declaration and `name` after `->` at a use; a parameter's references may include the `$url` of a docblock's `@param`. With `includeDeclaration: false` the `use Ns\Name;` lines are left out too (3 files of `SearchResponse` answered as 1; **probe**), so `references` asks with `true` and drops the declaration itself, which it knows by its file and selection range. `Foo::class` and a differently-cased spelling (`userresponse`) are not returned either way. The references of a method include the overriding methods in subclasses and the declaration in the parent; those of a class constant include the whole hierarchy (194 edits in 45 files for one constant in the project probed).
- **Diagnostics:** by default pushed for every opened file, an empty list when clean: about 1.0 to 1.2 s after `didOpen` or `didChange`, a second push 0.9 s later, and after `didClose` and `didOpen` an empty reset at 20 ms before the real one at 1 s (**probe**); a dependent file again about 1 s after a change in its dependency. tocapu has them run on save instead (`diagnostics.run: "onSave"`): then `didOpen` and `didChange` bring no push at all, `didSave` the saved document's at once (7 to 90 ms, **probe**) and every other open document's right after it; a document already diagnosed for the text it holds gets no push, so the state before an edit is taken from the push that followed the last text sent, and a save is told of only when there is none (Intelephense declares no save support; `didSave` is sent regardless, 50 ms after the texts so that an open's clear of what the server held is counted first). **The symbols of the other documents.** The server diagnoses a document against the symbols it holds of every other, which it read when it opened them or last outlined or diagnosed them: a `didChange` parses the new text but reads nothing (**source**, its `applyChanges`). So after a rename, a use site diagnosed before the renamed declaration was read again resolved the old name: **measured** (daemon cold, a clone of the project probed), a constant with 194 edits in 45 files ended "17 new errors: … Undefined class constant" and `diagnostics` of a use file showed them for minutes after; a method overridden in 30 classes ended "… does not implement method 'parse'". Now every open document whose symbols were not read since its text was sent gets an outline request before the one `didSave` of a rename (§3.5; before the state before the write is taken and again before the one after it), and a push counts only while no text, file change or symbol re-read followed it: `diagnostics` of a file whose stored push is older than that sends its text again, unchanged (`Client::touch`, which makes the server parse and drop its diagnosis), tells of the save and takes the new push (measured: a cold rename waited 5 s for a push that the server, having diagnosed the file when its index run ended, did not send again; now 1.0 s). **The store of 50.** Intelephense keeps the diagnostics of at most 50 documents and, when it drops the oldest for a newly diagnosed one, publishes it empty with `isClear` (**source**, its diagnostic store; **measured** with a raw client: with 64 documents open, each push after the 50th was followed by such an empty one for the earliest document). That is not a diagnosis: it is ignored, the last real push stands, and the file is diagnosed again when a change came after that push (before: with 64 documents open the third and fourth method rename in a row reported "4" and "10 new errors" of vendor types that were only missing from the state before the write). The wait for PHP is 6 s with no quiet (§3.6); in a rename both waits together take at most 10 s (§3.7 step 7), and the files past it are reported as not checked.
- **Rename:** none offered (`renameProvider: false`; `prepareRename` and `rename` answer `null`), so §3.7 step 8 applies. `implementationProvider` is `false` too, so the hierarchy is walked through the references of each class's name, which does not find a class the index does not know: in the project probed, which has no `vendor`, `Controller` is not found and the answer says that overrides above it were not checked.
- **A file that moved with its class** (§3.7 step 8; **probe**, daemon cold, on the clone): `didClose` of the old URI brings its empty "clear" push at once, which is dropped since the path is gone; `workspace/didChangeWatchedFiles` with Deleted and Created starts one index run ("2 files indexed in 0s", 0.2 s) that ends with `indexingEnded`; `didOpen` of the new path brings nothing (on save); `didSave` diagnoses it 40 ms later with the same 78 items the old document had, and every other open document right after it; a Changed event for a file that is open starts a run of one file and a second push of the same items, which changes nothing. So a rename of `UserResponse` (5 edits in 3 files, the file moved) took 1.2 s cold and 0.4 s warm, `ProfileController` (5 edits in 3 files) 0.4 s, and a rename back through the new path 0.4 s, `git status` empty after each round trip. `definition` asked at a use of a type whose class is not installed answers `[]`, so such a line stays among the possible uses (step 9): of `SiteList/parse` → `parseZz` (31 edits in 31 files, 0.8 s), `$parser->parse(` of `ParseCommand.php:216` was listed first and `$phoneNumberUtil->parse(` and `PhoneNumber::parse(` (libphonenumber, not installed) after it.
- **Not in this version:** changed by the rename: `::class` uses, strings, comments and configuration files (§3.7 step 9 lists where the old name remains); the old file name inside a `require`, YAML, XML or `composer.json` when a class-like's file moved; a PHP file whose stem is not the class's name; the licensed Intelephense's own rename.

---

## 5. Dependencies

The question the owner left open: **only the standard library, as Quipu, or a few crates.** Both, honestly.

### 5.1 What the program has to do, and what each way costs

| Need | With `std` only | With crates |
|---|---|---|
| JSON | Quipu's `src/json.rs`, 513 lines, copied (same owner, same licence). Values, not typed structs: every LSP message is read with `get("range")?.get("start")…` | `serde`, `serde_json`, derive macros: typed structs, less code to read, the fastest parser there is |
| MCP over stdio | Quipu's `src/mcp.rs` (688 lines) as the model; fewer methods, but calls run on threads here (§1.1) | `rmcp`, or serde structs by hand |
| LSP messages | About twenty messages written by hand over JSON values; estimated 600 to 900 lines with the capability object | `gen-lsp-types` 0.11 (generated from the specification's own model; rust-analyzer and Astral's ty use it): every type exists, including the hundreds not needed |
| LSP transport | `Content-Length` framing over `ChildStdin` and `ChildStdout`: about 60 lines | the same by hand, or `lsp-server`'s message type |
| Concurrency | Threads and channels: one reader per language server, one thread per connection. At 6 servers and a few dozen sessions that is under a hundred mostly sleeping threads | `tokio`: tasks, timeouts and cancellation as library features |
| Unix socket (macOS) | `std::os::unix::net` | the same, or `interprocess` |
| Named pipe (Windows) | The client side is `OpenOptions` on `\\.\pipe\…`, plain `std`. The server side is not in `std`: `CreateNamedPipeW`, `ConnectNamedPipe`, `WaitNamedPipeW`, `GetSecurityInfo`, and a security descriptor that lets in only the current user (§6), declared by hand | `interprocess` 2.4, or `windows-sys` for the declarations |
| Process control | `std::process` with `creation_flags` (Windows) and `process_group` (Unix) covers starting. By hand: Job Object calls (3 functions), the user's SID (3 functions) on Windows; `kill`, `setsid`, `getpeereid` on macOS | `windows-sys`, `libc`, or `command-group` |
| File lock | `std::fs::File::try_lock` (stable since Rust 1.89) | `fs4` |
| Watching files | not available; the walk of §3.5 instead | `notify` |
| Editing agents' TOML and JSON configuration | Quipu's `src/agents.rs` (1,678 lines) already does this for all four agents, comments preserved | `toml_edit`, `serde_json` |
| Hashing (file and symbol text) | 64-bit FNV or SipHash from `std`; it is change detection, not security | `blake3`, `xxhash-rust` |

**What `std` only really costs:**
1. **Hand-written `unsafe`.** About 14 Windows functions and 4 Unix ones, estimated 300 to 400 lines including the security descriptor. This is the part where a mistake is a security bug (a pipe that other users can open) and not a failed test. It needs its own tests (§8.3, "another user cannot connect").
2. **Untyped JSON.** A misspelled field name is found by a test, not by the compiler. Twenty messages, each with a fixture recorded from a real server, bound that.
3. **Parser speed.** A `documentSymbol` answer for a 5,000-line file is several hundred kilobytes; `references` to a common name can be megabytes. Whether Quipu's parser is fast enough for that is **not verified**; it was written for small messages.
4. **No async.** Timeouts and cancellation are written with channels and `recv_timeout`. That is not hard at this size; it is more code than `tokio::time::timeout`.

**What crates really cost:**
1. **A tree.** `serde_json` with derive, `tokio`, `interprocess`, `gen-lsp-types`, `notify`, `windows-sys` bring their own dependencies; the lock file would list on the order of 50 to 80 packages (an estimate from those crates' own manifests, **not verified** by building). Each is code that runs as the user in a process that edits source files and starts programs.
2. **Updates that are somebody else's schedule**, and a build that takes minutes instead of seconds.
3. **A second style in the owner's repositories.** Quipu's `DEPENDENCIES.md` begins "Quipu has **no crates**"; its JSON, MCP and agent-configuration code exists, is tested, and is the code this tool would otherwise replace with dependencies.

### 5.2 Recommendation

- **Decision (proposed; row 3 of §10): `std` only, with Quipu's JSON and agent-configuration code copied in, and three written conditions under which a crate is admitted.**
  1. Parsing a 5 MB language-server answer takes more than 50 ms *(tune)* in §8.2, or the hand-written parser is found wrong on real server output: admit `serde_json` (without derive).
  2. The hand-written Windows code grows past about 500 lines, or one memory-safety or access-control bug is found in it: admit `windows-sys` for declarations, then `interprocess` for the pipe.
  3. Async is admitted only if a measured need appears that threads do not meet. None is expected: the daemon's work is waiting for a handful of child processes.
- **Why:** the tool's reason to exist is to be the light, stable thing. The parts that crates would replace are small and mostly already written by the owner; the part that is truly easier with crates (types for all of LSP) is the part this design deliberately does not use, since it speaks twenty messages. The honest weak point is item 1 above, the `unsafe` pipe code, and it gets a condition of its own.
- **Copy, not share.** `json.rs` and the stdio loop are copied from Quipu with the source commit noted in the file header. **Rejected:** a shared crate for the two projects (a third repository and a version to keep in step, for 500 lines that have not changed since they were written). **Open** (row 11) only in that the owner may prefer it.
- **One thing to revisit when it arrives:** Unix sockets in `std` on Windows (`std::os::windows::net::UnixStream`) are merged for Rust 1.102 (**source** rust-lang/rust PR 165089; stable today is 1.100.1). If its access control is adequate (**not verified**), the named-pipe code and most of the `unsafe` disappear and both platforms share one transport. It is not waited for.
- **Toolchain:** pinned in `rust-toolchain.toml` as Quipu does (1.100.0), edition 2024, the same `fmt`, `clippy -D warnings` and test gates as Quipu's `CONTRIBUTING.md`.

---

## 6. Security

### 6.1 Who is trusted

| Party | Trust |
|---|---|
| The user, and every process running as the user | Full. A process of the same user can already read and write the same files; the daemon is not a boundary against it |
| Other users on the machine, and the network | None. They must not be able to connect at all |
| The agent | It is the user's process, but it may be acting on injected instructions. So the daemon is built so that the *worst* a tool call can do is small (§6.3) |
| The project's content | Data. It is never a source of commands, paths to run, or configuration for the daemon |

### 6.2 Who can connect

- **No network.** The daemon opens no TCP port, ever. **Rejected:** HTTP on localhost (any local process of any user, and any web page through a browser, can reach a localhost port; that class of bug is the usual one for local daemons).
- **macOS:** a Unix socket in `~/.tocapu/` (or the 0700 directory of §1.2). The daemon creates the directory with mode 0700, refuses to start if it is owned by someone else or more open, and checks each connection's peer with `getpeereid`: a peer whose user id is not the daemon's is closed.
- **Windows:** the named pipe is created with an explicit security descriptor granting access to the current user's SID only (the default descriptor lets Everyone read: **docs** https://learn.microsoft.com/windows/win32/ipc/named-pipe-security-and-access-rights), with `FILE_FLAG_FIRST_PIPE_INSTANCE` (the daemon then fails to start if some process already owns a pipe of that name, and says so, instead of joining it) and `PIPE_REJECT_REMOTE_CLIENTS`. The name is not a secret, so the front protects itself too: it opens the pipe with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` (the other end cannot act as the user) and, before sending anything, checks with `GetSecurityInfo` that the pipe's owner is the user's own SID; a pipe owned by anyone else is not spoken to. The user's SID is in the pipe's name, so two users on one machine have two daemons.
- **A test for each:** a second account on the machine tries to connect and must fail (§8.3). This is the test that the hand-written code of §5 is judged by.
- The `session` id in the protocol is a label. A same-user process can claim any session root; it could also just edit the files.

### 6.3 What a tool call can make the daemon do

Exactly this, and the list is closed:

1. Read files under the session's allowed roots and return parts of them.
2. Change files under the session's allowed roots, through three operations, each atomic.
3. Start one of the built-in language servers for the project that contains a file under those roots (its root may be above the session root, inside the same repository: §1.4), up to the limit of §1.5.

It cannot: run a command; choose which program is started or with what arguments; read or write outside the roots; create, delete or move a file; change the configuration; reach the network.

- **Paths.** Every path in a call is joined to the session root, made canonical by the operating system (`std::fs::canonicalize`: links, `..`, case and short names resolved), and compared, component by component, with the canonical allowed roots. The file must exist and be a regular file. On Windows, a path that after the drive letter contains `:` (an alternate data stream) or resolves to a device or a network share is refused. The check is made again on the canonical path at the moment of writing, and the write goes to that canonical path, so a link swapped in between cannot move the write outside. **Source:** S `src/solidlsp/ls.py:1077-1134` (rejects `..`), S `ls.py:2252` (follows links only in trusted projects).
- **Links.** A link inside the project that points inside an allowed root is followed. One that points outside is refused, for reading and writing.
- **A rename's edit is untrusted output of a language server.** Every file in it goes through the same check, and files in dependency or build directories are refused even inside the root (§3.7).
- **References outside the project** (into a dependency) are reported as a count and file paths, without the text of the line: the daemon does not read files outside the roots, even where the server names them.
- **Server commands** come from the table in the binary and paths in `~/.tocapu/config`, a file in the user's home. Nothing in a project and nothing in a tool call can add or change one: empty and relative entries of `PATH` are skipped (they mean the current directory, which is a project; an absolute entry is the user's own choice, as with an activated `.venv`), and a toolchain that a `rust-toolchain.toml` places inside the project is refused (§4.1).
- **What comes back to the agent** is file content, and may contain text written to mislead a model, exactly as the agent's own Read tool returns it. The tool's own words (errors, hints) never quote file content as if it were an instruction.

### 6.4 What the language servers do, which this tool does not control

Opening a project with a language server is not a passive act, and the user should know it is the same act as opening it in an editor:

| Server | Runs code from the project | Control |
|---|---|---|
| rust-analyzer | build scripts (`build.rs`) and procedural macros of the project and of its dependencies, through `cargo`; `cargo check` on save. A `rust-toolchain.toml` can make rustup download a toolchain (§4.1) | `rust.run_build_code = false` in `config` turns off build scripts, proc macros and check on save (analysis is then poorer). `cargo` still runs, and with it a `rustc-wrapper` that the project's `.cargo/config.toml` names |
| typescript-language-server, vue-language-server | by default the project's own TypeScript, and the modules that `vueCompilerOptions.plugins` in the chain of `tsconfig.json` names. tsserver takes its own plugins (`compilerOptions.plugins`) from the project only with `--allowLocalPluginLoads` (**source**: `tsserver.js` of TypeScript 6), which is not given | off by default: Node is started with `node_guard.js`, which lets it load code only from where the servers are installed (the user's global packages: npm and yarn may put there what a server needs); the Vue tools then go on without the plugin. `typescript.use_project = true` allows both |
| gopls | the `go` command, which honours `go.mod` (including downloading the toolchain it names) and `GOFLAGS` | none in the first version |
| pyright, basedpyright | the Python interpreter it finds (the project's virtual environment), to ask for its search paths | off by default (§4.4); `python.use_project = true` allows it |
| sourcekit-lsp, flags | what the compiler flags of `compile_commands.json` or `compile_flags.txt` name: a library (`-load-plugin-library`, `-plugin-path`, the CAS plugin) is loaded into the compiler service, a program (`-load-plugin-executable`, `-external-plugin-path`) is started, without a sandbox when `-disable-sandbox` stands beside it. The same flags in a response file, and in a `.swiftinterface` that a plain `-I` leads to, work too. `.sourcekit-lsp/config.json` can set such flags, a plugin of its own, and other folders to search; 6.4.4 asks whether the project is trusted, which tocapu never answers with yes, and then ignores the file | refused by default (`confine.rs`): the server is not started, or not given the file, when one of these files is in the folder of the file, in its `build/`, or in a folder above up to the root. `swift.use_project_flags = true` allows them |
| sourcekit-lsp, build server | the program that `buildServer.json` names, at once; one in `.bsp/*.json` after the question about trust | refused by default, in the same folders; `swift.use_build_server = true` allows it |
| sourcekit-lsp, package | `Package.swift`, in SwiftPM's sandbox; the programs that its `unsafeFlags` name, **without** one (measured) | none: a package is a program, as a crate with a `build.rs` is |
| clangd | flags from `compile_commands.json`, `compile_flags.txt`, `.clangd`, response and configuration files, from the project or a folder above it. With `--offload-arch=native`, `--offload-arch-tool=` and `--amdgpu-arch-tool=` start the program they name, and a compiler path in the project the `amdgpu-arch` beside it; `/usr/bin/make` named so runs the project's `Makefile`. In Apple's clangd `-Xclang -fcas-plugin-path` loads a library. `-fplugin` and `-Xclang -load` do nothing in clangd, and the compiler named in the database is not run | off by default: clangd can start no process, whatever the flags say. macOS: a `sandbox-exec` profile, which also lets it load libraries only from where systems and toolchains are installed. Windows: it is created suspended and without a console, put into a job object that holds one process, and only then runs, so a shim that starts the real clangd is refused; libraries cannot be limited there, so a clangd that follows `-fcas-plugin-path` (that of the Swift toolchain, by its source) is refused; it is asked with a file of tocapu's own. The clangd of LLVM (21, 22 and main, by their source) has no flag that loads one. `cpp.use_project_tools = true` leaves both out. Nothing on Linux, for which there is no release |
| Intelephense | nothing found (1.14.4, **source**: `lib/intelephense.js`): it parses PHP files, reads `composer.json` for the namespace map and its own stubs. The processes it can start at all are `npm config get prefix` and `yarn global dir` (vscode-languageserver's lookup of the global packages) and two Windows ACL helpers; it started none of them in a probe with fake `npm`, `yarn` and `php` on PATH (`diagnostics`, `references`). Its cache is `<home>/cache/intelephense`, given as `storagePath` and `globalStoragePath` | none needed |
| Dart analysis server | the plugins the nearest `analysis_options.yaml` names (top-level `plugins:`, the new system; `analyzer: plugins:`, legacy and deprecated): each plugin's isolate is started when the workspace opens, after `dart pub upgrade` fetched it from pub.dev or git when the entry is not a path (measured with server 3.14: a `path:` plugin's code ran 17 s after `initialized` with no file opened, and 1 s warm). The file is looked for from the workspace root down through every folder but hidden ones, through links to folders too (measured: the plugin of a file in `build/x`, `Pods/x`, `node_modules/x` and a linked folder ran at the workspace's start; one in `.hidden/x` ran neither then nor after a file there was opened), and from the root up to the top of the file system, three levels above the workspace measured; a nearer file shadows a further one. The legacy form started nothing in a 3-minute probe (**not verified** that it never does). The server has no switch for plugins, and `DART_SERVER_DISABLE_PUB_COMMAND` does not stop them (measured) | off by default (`dart.rs`): the options files that apply to the root's files are read line by line, not parsed, as a parser that differs from the server's in one form lets a plugin through. The word `plugins` outside a comment means a refusal with the file and the line (a path, `plugins/**`, does not); `include` is read as `include: <uri>` at the start of a line or as `include:` with a list of `- <uri>` below, and followed through relative paths, `file:` URIs and `package:` URIs through the package list; any other form of it, an escape, an anchor, an explicit key, an unusual line break, or an include tocapu cannot resolve (percent-escapes in a `package:` URI, another scheme, a host) is a refusal too, so a harmless file in an unusual form is refused as well; a plain include whose target is missing stays harmless, as the server cannot read it either. An entry of the package list without `rootUri` is passed over, as Dart does (**source**), and a folder named `analysis_options.yaml` is no options file. A file included by two options files is read for each, as the package list can differ. `dart.use_project_plugins = true` allows it. Before each call to a running server the known files are read again, outside the lock of the servers; the walk that finds new ones is repeated after 20 times as long as it took, 5 s at most. There is no way to answer without running the plugin, so a Flutter project with `custom_lint` needs the line. The server runs no `pub` command for the project (`DART_SERVER_DISABLE_PUB_COMMAND=true`; a plain open ran none in 3.14, measured) |
| bash-language-server | `shellcheck`, started with the project as the working folder: it parses the open script, and the files a `.shellcheckrc` names by `source-path`, and runs nothing of it. `shfmt` serves formatting requests, and hover and completion run `bash --noprofile --norc -c "help <word>"` with the word under the cursor (5.6.0, **source**: `out/util/sh.js`); tocapu asks for none of these. The explainshell service, to which hover would send the command line, is off by default | tocapu answers the `bashIde` configuration with the `shellcheck` it found on the user's PATH, by its absolute path, or with none; a bare name would be looked up in the project's folder first on Windows (**not verified** there), and on unix it is looked up in PATH only. `shfmt` is set to none (measured: the server started shellcheck, by the path given, and nothing else) |

- **Flags of a project (measured 2026-12-23, macOS, sourcekit-lsp 6.4.4, Apple clangd 21; a harmless program or library that leaves a file):** in 0.2.2 a `diagnostics` call ran it.
  - **Swift: the files are refused as a whole, not read for allowed flags.** A list of allowed flags was the first plan and does not hold: `-I`, which every real database has, is enough, because a `.swiftinterface` in that folder carries flags of its own. The server has no switch that turns the files off (`--compilation-db-search-path` with a folder that does not exist changed nothing). A package does not make the file beside it safe: with a `Package.swift` that does not parse, the server took the database. Nor can the server be sandboxed: macOS starts the compiler service outside of it, and SwiftPM makes a sandbox of its own, which cannot be nested.
  - **The files are looked for each time a call opens a file,** not only at the start: a branch switch can bring them, and the server reads those of a folder below the root when a file there is opened. New text of a file that is open already goes to the server without the look; it did not make the server read flags that had appeared since (measured). What is left is the moment between the look and the server's own.
  - **C and C++: the flags are not judged at all.** They come from too many places (a YAML file with escapes, response files that name others, a `clang.cfg` beside the compiler), and refusing an unknown flag would refuse most embedded projects. What they lead to is forbidden instead, so an ordinary project works as before and files that appear later are covered. A plugin that is refused shows as an error of the file.
  - **The sandbox of clangd** forbids `process-fork`, not programs by their place: the first version allowed those of `/usr` and `/Applications`, and a review ran the project's `Makefile` through `/usr/bin/make`. A program that replaces itself (`exec`) needs no process, so shims of that kind work, except into the project; a script that starts others before clangd does not. `/usr/bin/clangd` is a shim that starts `xcodebuild` when its cache is empty, so tocapu asks `xcrun` for the clangd behind it and starts that. That is tried before the server starts, with `--version`, and the message then names the switch, as it does where no sandbox can be made (tocapu inside another one). clangd asks `xcrun` for the SDK and no longer can: tocapu asks and passes `SDKROOT`. Libraries come from `/usr`, `/System`, `/Library`, `/Applications`, `/opt`, `/nix`, the chosen Xcode and the `lib` beside clangd, never from the project's repository.
  - **Windows (measured in CI with the clangd of LLVM):** the program that a flag names runs with `cpp.use_project_tools = true` and does not without it. **Rejected:** to set the limit after `initialize` to the number of processes counted then: the program still ran there. **A clangd that gives no clear answer about `-fcas-plugin-path` is refused too,** and must stay so (measured in CI on the clangd of Xcode 16.0 to 26.6, macOS): that of 26.4 to 26.6 loads the library and crashes before it reports anything; that of 16.0 to 16.2 reports no error, yet loads the library when `-fcas-include-tree` stands beside the flag. **Not verified:** the refusal of a clangd with the CAS flag on Windows (the question itself was tried on Apple's); older versions of sourcekit-lsp, which may not ask about trust (`--bypass-workspace-trust` stood in for them); a clangd from Homebrew, Nix, mise or asdf.
- **Decision: there is no per-project trust prompt.** The agent that asks for a project's symbols is already building and testing that project. A daemon has no screen to ask on, and a prompt the agent could answer protects nothing. The table above is in the README, and each row says what switch it has. **Source:** Serena introduced "trusted projects" for the TypeScript case (S `CHANGELOG.md:29-33`).
- **Resource limits:** at most 6 servers; no memory limit on servers in the first version (rust-analyzer and tsserver size themselves by the project); `tocapu status` shows each server's process id, root, state and age. Files of the project that tocapu reads itself (a scan for names, a change to hand to a server, a project file, the text of a rename) are regular files, no links, below the canonical root once their own path is canonicalized, of at most 8 MB; anything else is refused or skipped without being read (`tools::project_text`).
- **Logs** hold paths, server names, timings and servers' error output; never file content or tool arguments' `text`.

---

## 7. Install and update

### 7.1 One binary

- **Where it comes from:** the releases of the project's repository, one archive per target (`x86_64-pc-windows-msvc`, `aarch64-apple-darwin`, `x86_64-apple-darwin`), with a `SHA256SUMS` file; `install.ps1` and `install.sh` fetch the right one with the system `curl`, verify the sum, and put `tocapu` in `~/.local/bin`. This is Quipu's arrangement, file for file. Also `cargo install --git <repository>` for whoever has a toolchain.
- **Rejected:** an npm package that wraps the binary (it puts Node's start time in front of every session, which is the thing measured in §8.1); PyPI or `uv tool` (the mechanism whose failure is part of the baseline); Homebrew and winget in the first version (two more places to publish for one user; later). crates.io is **Open** with the name (row 1).
- **A Mac binary** fetched with `curl` carries no quarantine mark, and the Apple-silicon linker signs it ad hoc. **Not verified** on a Mac in this session.

### 7.2 The agents

`tocapu install` finds which agents are installed and adds the server to each; `--agent <name>` limits it; `tocapu uninstall` removes exactly what was added. It writes the absolute path of the binary, because agents start servers with a `PATH` that may not have `~/.local/bin`. The code for finding and editing these files is Quipu's `src/agents.rs`, which does it for the same four agents today.

| Agent | What is written | Start limit, tool limit (default) | Notes |
|---|---|---|---|
| Claude Code | `claude mcp add --scope user tocapu -- <path> mcp` (it edits `~/.claude.json`) | 30 s, effectively none | loads `instructions` (cut at 4,096 characters); defers tool definitions until needed; warns above 10,000 tokens of tool output and cuts at 25,000 |
| Codex | `~/.codex/config.toml`: `[mcp_servers.tocapu]` `command = "<path>"`, `args = ["mcp"]`, `startup_timeout_sec = 30`, `tool_timeout_sec = 60` (written explicitly) | its documentation says 10 s and 60 s, its code 30 s and 300 s | starts the server in a Job Object on Windows; filtered environment |
| OpenCode | `~/.config/opencode/opencode.json` or `.jsonc`: `mcp.servers.tocapu = { "type": "local", "command": ["<path>", "mcp"] }` | 30 s, hours | the only one with reliable `roots/list` |
| Mistral Vibe | `~/.vibe/config.toml`: `[[mcp_servers]]` `name = "tocapu"`, `transport = "stdio"`, `command = "<path>"`, `args = ["mcp"]` | 10 s, 60 s | Job Object on Windows; `instructions` not shown to the model as far as its code shows |

**Source:** each agent's documentation and code, read 2026-12-14 (notes kept with the research); Quipu's `src/agents.rs` for the file formats, which are in use. **Not verified:** each row by installing into the running agent; it is step 7 of §9.

What follows from the table, and is already in the design:
- The front must answer `initialize` well inside 10 s: it answers from constants (§1.1).
- A tool call must end inside 60 s: the deadline is 45 s (§1.5).
- Output must stay far below 25,000 tokens: the ceiling is 20,000 characters (§2.3).
- The 267-character `instructions` fit every limit; because one agent may not show them, nothing essential is only there: each tool's description stands alone.
- **`tocapu install` does not touch Serena's entry or the owner's rule files.** Both tools can be configured side by side while §8 is being run; switching is the owner's act at step 8.

### 7.3 Updating while everything is running

**There is no `tocapu update` command in the first version: updating is running the install script again.** The script already has `curl` and the checksum; the binary has no HTTPS of its own (§5).

The baseline has an update that broke the installation because files were in use. Here there is one file, and the **probe** shows what Windows allows for a running executable: it cannot be overwritten or deleted (error 5), it **can be renamed**, and a new file can then take its name; the renamed file can be deleted once the last process running it has exited.

The install script, when a copy exists:
1. Downloads the archive to a temporary file in the same directory and verifies its checksum.
2. Windows: renames `tocapu.exe` to `tocapu.exe.old-<n>`, renames the new file to `tocapu.exe`. macOS: renames the new file over `tocapu` (the old file's contents stay alive for the processes running them; a signed binary must never be overwritten in place).
3. Runs the new `tocapu stop --retire`, which tells the daemon to retire (§1.3). Running fronts keep running the old code and keep working, since the protocol number says whether they can; the next front starts the new daemon.
4. Deletes `tocapu.exe.old-*` files that are no longer in use; any still in use are deleted by a later start.

At no point is there a moment without a complete, runnable `tocapu` at its path. **Tested as M6 of §8.1:** update with three sessions connected and a call in flight.
- **Rejected:** stopping all sessions first (it is what a person has to do with Serena today, by hand); an `update` subcommand (a second copy of the script's logic, and it would need `curl` started from the binary).

### 7.4 `tocapu doctor`

Prints, and with `--write` records in `config`: the binary's path and build; whether a daemon runs, and which way it was started; for each of the four languages the server found, its version, and the install command if it is missing; for each agent whether the entry exists and points at this binary; the allowed roots. It is the answer the tools point to when something is missing, and it is run by a person, in a terminal, with a person's environment (§4.0).

---

## 8. Measurement

**The rule:** every later statement that this tool is faster, lighter, more correct or more stable than Serena is one of the numbers below, with its date and machine, or it is not made. A number that has not been taken is written as "not measured".

Everything is run by one harness: a small MCP client over stdio that can start either tool, with a table that maps the seven operations to each tool's names (`symbols` ↔ `get_symbols_overview`, `find_symbol` with `body` ↔ `find_symbol` with `include_body`, `references` ↔ `find_referencing_symbols`, `replace_symbol` ↔ `replace_symbol_body`, `insert` ↔ `insert_before_symbol` and `insert_after_symbol`, `rename` ↔ `rename_symbol`, `diagnostics` ↔ `get_diagnostics_for_file`). It is built first (step 0 of §9), so Serena's numbers exist before any of this tool's code does. It lives in the repository and is `std` only like the rest.

### 8.1 The baseline

Measured on the owner's PC, Windows 11, 2026-12-14, Serena 2.1.0, on a Rust project of about 40 source files.

| # | What | Serena 2.1.0 | Target *(tune)* |
|---|---|---|---|
| M1 | Server start to the answer to `initialize` | 3.3 s | under 0.05 s (Quipu's server, built the same way: 0.01 s) |
| M2a | First tool call, an outline of one file, cold | 21 s | under 1 s (the server itself answers an outline 0.3 s after its start: **probe**) |
| M2b | The same on a second start of the server | 2.4 s | under 0.1 s when another session has already used the project |
| M3 | Memory of an idle session (private bytes) | 96 MB, in two Python processes | front under 3 MB; plus one daemon under 10 MB for all sessions |
| M4 | Added by using it on a Rust project | rust-analyzer, 77 to 290 MB, per session | the same server once per project, whatever the number of sessions |
| M4b | Seven sessions | about 1 GB | 7 × M3 front + daemon + one server per distinct project |
| M5 | `tools/list` | 21 tools, 26,000 characters | 7 tools, 4,113 characters (counted, §2.4); CI fails above 4,500. Paid in full per session by Codex, OpenCode and Vibe; Claude Code defers tool definitions |
| M6 | Updating while sessions run | an incident, not a timed run: `uv` updating Serena while servers ran left the installation broken (files in use) | succeeds with 3 sessions connected and a call in flight; all three sessions keep working |

The numbers in the table were handed over. **Step 0 took them again with the harness (2026-12-14): `bench/results/2026-12-14-windows/README.md`.** They agree except M2a (2.6 s on a clean checkout; 22.9 s was seen once and could not be produced again), M4 (413 MB private for rust-analyzer) and M4b (1.68 GB). Serena passed C1 on every Rust symbol tried and has one class of C5 failure (references on `impl` lines). There is no macOS baseline; it is taken at step 8, when both tools are run on a Mac.

### 8.2 Performance

On the pinned repositories of §8.3, both tools, both systems. Each is the median and the worst of 20 runs.

| # | What |
|---|---|
| P1 | Each of the seven operations, server loaded: time from request to answer |
| P2 | First cross-file call (`references`) after a cold start: time, and whether the answer was complete (compared with the answer of a loaded server). An incomplete answer is a correctness failure, not a fast time |
| P3 | Daemon overhead: P1 through front and daemon minus the language server's own time for the same request |
| P4 | Characters returned per operation, for the same question (the tokens the agent pays for) |
| P5 | The walk of §3.5 on each repository: time, and on the largest repository the owner works in |
| P6 | Parsing the largest answer seen (§5.2 condition 1) |
| P7 | rust-analyzer: first `references` with cache priming on and off; memory with each (§4.1) |

### 8.3 The correctness suite

**Repositories**, pinned by commit at step 0 and never moved without re-running the baseline: `BurntSushi/ripgrep` (Rust), `colinhacks/zod` (TypeScript), `spf13/cobra` (Go), `pallets/flask` (Python), and Quipu (Rust; the owner's own code, where a wrong edit would be noticed). *The four public ones are a proposal; any well-known project of moderate size with a fast test or type-check command will do.* Each run starts from a clean checkout in a temporary directory.

| # | Task | Passes when | Why this one |
|---|---|---|---|
| C1 | **Identity.** For every symbol of every source file: read its text, replace it with the same text | the file is byte for byte unchanged, for every symbol; refusals ("shares its line", ambiguous) are counted separately and listed | It is the invariant of §3.1. It needs no human judgment and covers thousands of symbols per repository, including every range quirk a server has |
| C2 | **Replace.** For a sample of 50 functions per repository: replace the body with a version that has one added statement | the diff is exactly the added line; the project still builds or type-checks | An edit that is real, with an oracle |
| C3 | **Insert.** Before and after a sample of 50 symbols, insert a small declaration | the new declaration is where it was asked, comments stay attached to their symbols, the project still builds | Serena's `insert_before` landed below doc comments for two of three probed servers |
| C4 | **Rename round trip.** For a sample of 30 symbols per repository (functions, types, methods, fields): rename to a fresh name, build, rename back | after the first rename the project builds or type-checks; after the second the tree is byte for byte the original (symbols whose rename changes syntax, such as a TypeScript shorthand property `{foo}` becoming `{foo: bar}`, are checked by the build only) | A rename that misses a file fails the build; one that touches too much fails the round trip |
| C5 | **References.** For 50 symbols whose name occurs nowhere else as a word in the repository | the set of reported lines equals the word search minus the declaration and comments | An independent oracle for the one read operation where a wrong answer causes damage. Run twice: on a loaded server and as the first call after start (P2) |
| C6 | **Staleness.** Change a file from outside (as the agent's own editor would), then at once: outline it, find references across it, replace a symbol in it | every answer reflects the new content; the replace is refused by the seen-check or applied to the new text, never to the old ranges. Also: change a closed file that uses a symbol, and rename that symbol within the same second (§3.7 step 4) | Serena's history has this class repeatedly (§3.5) |
| C7 | **Two sessions.** Two sessions replace two different symbols of one file at the same moment; then the same symbol | both edits are present; for the same symbol, one wins and the other is refused with the current text | The daemon's lock, and the reason for one daemon |
| C8 | **Failure injection.** Kill the language server during a read, during a write before its commit, and suspend it; kill the daemon during a read and during a write; make the disk refuse the rename (a file held open on Windows) | reads recover on their own or say "call again"; no file is ever half-written; a failed write names the state of each file; with a suspended server, calls answer "call again" at the deadline and `tocapu restart` replaces it | The claims of §1.5, §1.6 and §3.4 |
| C9 | **Access.** A second user account tries to connect to the pipe or socket; a call names a path outside the root through `..`, an absolute path, a link, and (Windows) an alternate data stream; a rename whose edit touches a dependency directory | all refused, nothing read or written | §6. The first is the test of the hand-written pipe code |
| C10 | **Text fidelity.** C2 on files with CRLF endings, mixed endings, a byte-order mark, no final newline, tabs, and non-ASCII text before the symbol on its line | the diff is exactly the edit | §3.4 and the position conversion of §4.0 |

Results are reported per language, per system and per tool as passed, failed and refused. **Serena is run through the same suite.** Where Serena fails a task this design claims to fix, that is the evidence for the claim; where this tool fails and Serena passes, the tool is not ready to replace it for that language.

### 8.4 What agents do with it

Counted from the daemon's log during the owner's ordinary work, after step 8; these decide the *(tune)* and **Open** items and cannot be measured beforehand.

| # | What | Decides |
|---|---|---|
| B1 | `replace_symbol` refused by the seen-check, per 100 replaces; and how often the very next call repeats it unchanged | row 5 of §10: if nearly every refusal is followed by the same call, the check is only costing a round trip |
| B2 | After an edit that reported new errors: does the next edit touch the reported lines | whether diagnostics after edits earn their place (Serena ships them off, §3.6) |
| B3 | Calls answered "still loading", per session | row 10: starting servers early |
| B4 | Calls refused as "shares its line", by language | whether §3.2 needs a statement-level rule |
| B5 | Outputs cut at the ceiling, by tool | the 20,000 |
| B6 | Servers stopped idle and started again within 10 minutes | the idle time |

---

## 9. Order of work

Each step ends in something that runs and a test that says it works. No step needs a decision that is not in this document or in §10.

| Step | Build | Done when |
|---|---|---|
| 0 | The harness of §8 (an MCP client that starts a server, calls a tool, times it, reads the process's memory) and the pinned repositories. Run M1 to M5, P1, P4, and C1 and C5 for Rust and TypeScript against **Serena** on Windows | the baseline numbers are reproduced by the harness and Serena's C1 and C5 failures are listed. The remaining tasks are run against Serena when the step that builds each one is done, and everything on macOS at step 8 |
| 1 | `tocapu mcp`: the MCP front alone, with the seven tools declared and every call answering "not implemented", plus a stub `tocapu daemon` that only holds the lock and writes a heartbeat, started the way §1.6 says. Configure it in all four agents by hand | M1 and M5 are measured; each agent lists the tools; what each agent passes as working directory and environment is written down (the unverified points of §1.4 and §7.2); **the stub daemon is still alive after each agent's session ends, on Windows and macOS**. This settles the largest risk of the design (row 4 of §10) before anything is built on it |
| 2 | The LSP client of §4.0 inside the front (`--no-daemon`), and `symbols` for Rust | `symbols` works on Quipu from Claude Code; M2a is measured; the probe of Appendix B is repeated by the real client and agrees |
| 3 | `find_symbol`, `references`, `diagnostics`; then the other three languages, each starting with a probe run (Python for the first time, and TypeScript 7's server beside typescript-language-server) | C5 passes for four languages; Appendix B has no unprobed column; rows 7 and 8 of §10 can be decided on evidence |
| 4 | `replace_symbol` and `insert`: the symbol text of §3.2, the checks of §3.3, the write of §3.4 | C1, C2, C3, C6, C10 pass for four languages on Windows and macOS |
| 4b | Diagnostics after `replace_symbol` and `insert` (§3.6) | the errors an edit introduces are reported and old ones are not, for four languages; C1 to C3 still pass with it on |
| 5 | `rename` | C4 passes |
| 6 | The daemon: protocol, start and survival on both systems, sharing, idle shutdown, crash handling, the pipe's access control | M3, M4, M4b measured; C7, C8, C9 pass; the daemon survives the end of a session under each of the four agents on Windows and macOS |
| 7 | `install`, `uninstall`, `doctor`, release archives and install scripts | a clean machine goes from the install script to a working tool call in each agent; M6 passes |
| 8 | The whole of §8 for both tools; the owner switches his rule files from Serena to this tool, for the languages where the suite says so | the comparison is written into the README as numbers; §8.4 starts counting |

Steps 2 to 5 run without a daemon on purpose: the edit logic is where correctness lives, and it is tested alone before the process model is added around it. The daemon changes where the code runs, not what it does.

---

## 10. Decisions the owner has to make

**Decided by the owner, 2026-12-14:** row 1, the name is `tocapu`; row 3, `std` only, no crates; and the tool set of §2.1 stays seven separate tools (no single tool with a help argument, and no experiment for one). The other rows are not answered yet: work proceeds on the proposed answer of each, and a step that depends on one says so in its report. Step 0 depends on row 11 only (it copies Quipu's `json.rs`).

| # | Question | Proposed | Why it is yours |
|---|---|---|---|
| 1 | The name | **`tocapu`** (the square symbols woven into Inca cloth: each a sign with a fixed place; it sits beside Quipu). Checked 2026-12-14: free on crates.io; on GitHub no organisation or user of that name and only a few empty repositories. Others, all free on crates.io: `kamayuq` (the quipu keeper; a GitHub user of that name exists), `pirca` (Inca fitted stonework; a GitHub user of that name exists), `symlathe`, `symgate` (plain descriptive names; no GitHub organisation) | It is the public face, the command typed every day, and hard to change once agents' configurations name it |
| 2 | Licence | **MIT OR Apache-2.0**, as Quipu. Nothing is copied from Serena; Appendix A says what could be | It is your project's licence, and it decides what may ever be taken from Serena's MIT part |
| 3 | `std` only, or crates | **`std` only**, with the three written conditions of §5.2 | It is the house rule of your other project and a long-term cost either way; §5.1 lists both honestly |
| 4 | How the daemon outlives a session on Windows | **Start it through WMI** (tested: survives both ways agents kill servers), falling back to an intermediate process. Not registered at logon | The alternative, a logon task, changes the user's system at install; the tested way depends on PowerShell and WMI being allowed |
| 5 | `replace_symbol` on a symbol the session has not read through this tool | **Refuse once and show the current text** (§3.3) | It is one more round trip in exchange for never overwriting unseen code; an agent that read the file with its own Read tool pays it. B1 measures the price |
| 6 | `find_declaration` and `find_implementations` | **Not in the first version** | You use Serena's tools daily and know whether you miss them; each adds about 500 characters to every session |
| 7 | The Python server | **basedpyright**, with pyright accepted as the same thing; ty probed at step 3 | Python is the unprobed language; you may already have a preference from your own projects |
| 8 | The TypeScript server | **typescript-language-server** now; TypeScript 7's native server if it passes the suite at step 3 | The native server would remove Node from the picture; it is new |
| 9 | Installing language servers | **Never automatically**; `doctor` prints the commands | Convenience against a tool that downloads and runs code |
| 10 | Start a project's servers when a session connects | **No** | Hides the first call's loading time, costs memory in sessions that never call; B3 decides |
| 11 | Quipu's JSON and agent-configuration code | **Copy** it, with the source commit noted | Both are yours; a shared crate is the alternative |
| 12 | Errors reported after each edit | **On**, new errors only, at most ten lines | Serena has this and ships it off (§3.6); B2 measures whether it helps |
| 13 | Linux | **Not tested in the first version.** The macOS code is ordinary Unix code and should mostly work | You asked for Windows and macOS; a third system is a third column in every table of §8 |
| 14 | When the repository becomes public | After step 8, with the measured comparison in the README | Publishing is yours; nothing here depends on it |

---

## 11. Not verified

Stated plainly, so that nobody builds on them as facts. Each has the step of §9 that settles it.

**Settled at step 1 (2026-12-14, Windows; `bench/results/2026-12-14-windows/step1.md`):** under Claude Code, Codex and Vibe the server's working directory is the project; Codex and Vibe filter the environment (no `HOME`) and `std::env::home_dir` still answers; a daemon started through WMI is alive after each of the three sessions ends. **Found there, and not yet designed for:** Vibe starts a new front process for a tool call, so a session cannot be identified by the front's process (§1.3, §3.3). OpenCode and macOS remain unverified.

**Settled at step 2 (`…/step2.md`):** the probe of Appendix B repeated by the real client agrees for rust-analyzer; the first outline on a clean checkout takes 0.12 s (Serena 2.64 s). `symbols` was called by the model under Claude Code and under Codex.

**Settled at step 3 (`bench/results/2026-12-14-windows/step3.md`):** the four reading tools work on Rust, Go, TypeScript and Python. The Python server is basedpyright (the owner's decision, 2026-12-14); it lists parameters as children of functions and answers `workspace/symbol` with an empty list until its file list exists, both handled in the client. C5's word oracle cannot reach 50 of 50 on any language (docstrings, `super()` calls, same-named symbols); every failure of tocapu was read and none was the tool's. Open: files changed on disk while closed are not announced to the servers; session identity under Vibe (above) is still to be decided before step 4.

**Settled at step 4 (`bench/results/2026-12-14-windows/step4.md`):** `replace_symbol` and `insert` exist; C1 has no failure in 17,768 symbols written back on five repositories. `insert` puts its lines next to the anchor and keeps an existing blank line on their far side (§3.4 said only "one blank line separates"). Python variables are not editable as symbols: basedpyright reports only their name. Open: C2, C3, C6, C10 are not harness tasks yet; the owner chose to go on without a session identity that survives Vibe's process per call. Later the same day C2, C3, C6 (without its rename half) and C10 were added to the harness and pass on the five repositories on Windows; C10 found that `replace_symbol` rewrote the endings of unchanged lines in a file with mixed endings, fixed by keeping the bytes of lines common to both texts.

**Settled at step 4b (`bench/results/2026-12-14-windows/step4b.md`):** `replace_symbol` and `insert` report new errors as §3.6 says; `c4b` passes on the five repositories and C1 to C3 still pass. gopls pushes are matched by version (late pushes for older versions exist); of errors with the same text, those inside the edited lines are the new ones. Reading typescript-language-server's pushes cost 1.6 to 3.7 s an edit (no version, no end mark, nothing published for a clean file), so diagnostics for TypeScript are asked from tsserver through `typescript.tsserverRequest` (0.06 to 0.19 s), which replaces the push row of the table in §3.6. **Open:** errors an edit causes in other files.

**Settled at step 5 (`bench/results/2026-12-14-windows/step5.md`):** `rename` exists; C4 passes for 145 of 150 symbols on five repositories, with 3 refusals by the servers and 2 failures where tsserver renamed an override of a built-in member (`toString`, `message`) and the tool reported the new errors; the rename half of C6 passes. The dependency-directory check applies to the path below the session root only.

**Settled at step 6 on Windows (`bench/results/2026-12-14-windows/step6.md`):** the daemon exists as §1 describes; seven sessions on Quipu hold 102 MB in all (Serena 1,681 MB), a session's front 1.0 MB; C7, C8 (without the suspended server) and C9 (without the second account) pass on four languages. The pipe name carries a hash of the home directory, so a test home has its own daemon. A tool installed with `uv` from inside the Claude desktop app is invisible to a daemon started through WMI. **Open:** macOS; survival of the real daemon under each agent; the second-account test of §6.2.

**Settled at step 7 on Windows (`bench/results/2026-12-14-windows/step7.md`):** `install`, `uninstall`, `doctor`, the install scripts; M6 passes three times (update 2.0 s with three sessions and a call in flight, every session keeps working). Corrections to §7: `install` edits `~/.claude.json` itself instead of calling the `claude` program; a front running from a renamed old file starts the daemon from the current file beside it; between the two renames there is no file at the path for 1.5 to 1.9 ms, so "at no point" in §7.3 does not hold on Windows; the scripts need `TOCAPU_RELEASE_URL` until there is a repository. **Open:** the entries inside the real agents; macOS.

**Settled at step 8 on Windows (`README.md`, `bench/results/2026-12-14-windows/step8.md`):** Serena was run through C2, C3, C4, C6 and C10; the comparison is in the README as numbers. Seen in Serena 2.1.0 and absent here: every line of an edited file rewritten with CRLF, a rename by stale positions after an outside change, inserts below the comment, a rename that never answers. **Open:** macOS for both tools; P2, P3, P5 to P7; the counting of §8.4; the owner's rule files.

**Added after step 8 (`bench/results/2026-12-15-windows/step9.md`):** C and C++ (clangd), Kotlin (kotlin-lsp), Swift (sourcekit-lsp), Vue (vue-language-server beside typescript-language-server with `@vue/typescript-plugin`, the first one's `tsserver/request` relayed to the second), and a run on `.tsx` files. This corrects §1 and §4: a server now starts on its own thread and may outlive the call that began it (Kotlin's first start took 40 s); a language can need two servers; and for Swift the client reports changed files itself, because sourcekit-lsp watches nothing. **Open:** macOS; projects larger than the ones measured; a comparison with Serena on these languages.

**First run on macOS (2026-12-15, `bench/results/2026-12-15-macos/`):** all seven tools were run by hand on Rust, Swift, C, Go, TypeScript, Python, Vue and Kotlin, and C1 on every tenth symbol of swift-argument-parser. Found and changed: the daemon refused its home, which `install` and the log writer had made with the umask's 0755, so it never started (a home owned by the user is now narrowed to 0700); sourcekit-lsp names a function with its labels, `retry(after:)`, and selects its whole signature, so no Swift method could be found, read, edited or renamed by its bare name (Methods in C1: 33 passed, 8 refused, against 58 and 347 on Windows); `npm install -g typescript` now installs TypeScript 7, which has no `tsserver.js` (the hint names `typescript@6`). **Kotlin readiness:** kotlin-lsp answers `references` with an empty list until its build import and the index after it end, and for good when the import fails or finds no build file. It reports the import in `intellij/workspaceImportState` (`phase`, and per folder `status` `SUCCESS`, `FAILED` with "Gradle sync failed", or `BLOCKED` with "noBuildSystemFound"; kotlin-lsp 271.3588, **probe**). A call now waits for `FINISHED` and for its progress to end, as for the other servers in §1.5; when a folder did not import, `references` and `rename` are refused with the reason and a search by name says those files were not searched, so an empty answer never reads as "nobody calls this". A server that never sends the state (an older build imports inside `initialize`) is taken as loaded 10 s after start with no progress running.

**Swift without a package (2026-12-22, macOS, sourcekit-lsp 6.4.4):** run on a 251-file XcodeGen project (iOS, tests included) and on 9 loose files. `references` agreed with grep for three symbols (52 uses in 12 files, 8 in 4, 58 in 17); rename made 53 edits in 13 files, 10 in 4 (one line with two uses) and 46 in 17, and renaming back left `git diff` empty; an edit, an added file and a removed file from outside were each right at the next call; diagnostics of the open files were empty after each rename. Later (2026-12-23) the targets of the same project (an app, two extensions and tests that share sources) were read from its `project.yml`, and those of a small real `project.pbxproj` (an app and its tests, 3 files). Not verified: a large `project.pbxproj`, one with synchronized folders outside a snippet, an app without `import UIKit`, `project.yml` with several app targets, projects of thousands of files (the unit import after a build is bounded by 20 s, then answers may be partial), and Linux.
**PHP rename from references (2026-12-22, macOS; Intelephense 1.14.4; §4.6, §3.7 step 8):** run by hand on a throwaway clone of a Symfony project without `vendor`: four classes, two methods (one overridden in a subclass), a property and a constant renamed and renamed back; `git diff` empty afterwards and `php -l` clean on every changed file. Refusals seen: a name that is not an identifier, a reserved word, `__…`, the old name in another case, a name already taken in the class, a magic method. **Open:** a rename that touches dozens of files checks the diagnostics of at most 20 of them (before the 10 s bound of §3.7 step 7 it ran to the 60 s deadline: 39 s waiting for the pushes before the write, 18 s after it; with the bound 11.5 s in all, 2 files checked and 43 reported as not checked; with Intelephense told to run on save 1.5 s, 20 checked and 25 named, two paragraphs down); `::class` and another case of the name are not among Intelephense's references and are only listed by the scan; overrides are checked only through the references of classes the index knows; the licensed Intelephense's rename provider was not probed.

**Python root without a project file (2026-12-22, macOS; pyright 1.1.403 from a uv archive):** on a clone of a repository of 1,459 files (939 of them `.py`) with no `pyproject.toml` or `pyrightconfig.json`, whose `tools/audio` has a `requirements.txt` and a `setup.py` and is imported as `tools.audio.convert` by `tests/test_audio.py`. Before: the server ran in `tools/audio` and the references of `write_wav` were one file. Now: the root is the git root, `references` lists 2 in 2 files, `rename` made 3 edits in 2 files (`tests/test_audio.py` among them) and the scan found nothing left; `find_symbol write_wav` over the project finds it with no config file, which is why a Python directory search is not refused for a missing project file. `symbols` says "no pyproject.toml found" on every file of such a repository.

**PHP references with the `use` lines (2026-12-22, macOS; Intelephense 1.14.4; §2.1, §4.6):** `references` of `SearchResponse` on a clone of a Symfony project of 1,100 PHP files without `vendor`: with `includeDeclaration: false` 1 reference in 1 file; with `true` and the declaration taken out, 3 in 2 files, `src/AppBundle/Controller/SiteController.php:12` (`use App\Http\SearchResponse;`) among them.

**Files another program created, changed or deleted (2026-12-22, macOS; Intelephense 1.14.4, bash-language-server 5.6, Dart analysis server 3.14.0; §3.5, §4.6):** with the daemon started by one `symbols` call and then idle. PHP, on a clone of a Symfony project of 1,100 PHP files: two files copied in (`class CreatedLate` and a use of its `hello`) were found by `find_symbol CreatedLate` (1 match) and by `references hello` (1 reference, in the created file); a file rewritten and another created after the start made 2 references in 2 files, and `rename CreatedLate` made 3 edits in 3 files including both; after one file was deleted, `references` listed 0. Before the change the first two answers were 0 matches and 0 references. Bash, on a clone of a repository with a shell script: a function file created after the start and a file sourcing it gave `find_symbol` 1 match and `references` 1 file; after the sourcing file was deleted the server was started again (0.34 s for the call) and `references` listed 0. Dart: nothing is sent; a rewritten file, a created one and a deleted one were each right at the next call. Swift on loose files (tocapu's index): a created file was found at the next search and gone after its deletion. Not verified: a change within one modification-time tick that keeps the length; a `vendor` with tens of thousands of files (the walk stats each file of the language); bash-language-server forgetting a deleted file without a restart; Windows and Linux.

**Rename diagnostics bounded (2026-12-22, macOS; Intelephense 1.14.4; §3.7 step 7, §4.6):** `rename PARSER` of `SiteList` on a clone of a Symfony project of 1,100 PHP files: 194 edits in 45 files in 11.5 s (before the bound this rename ran to its 60 s deadline and ended "diagnostics skipped"); the answer said "no new errors in 2 files (intelephense)" and "diagnostics of 43 files were not checked (the 10 s for them was spent)" with eight file names and "… 35 more" (the wording of that line is that of the next paragraph since), the listing of edits and the scan for the old name unchanged; `git checkout` afterwards.

**PHP rename in 1.5 s (2026-12-22, macOS; Intelephense 1.14.4; §3.5, §3.6, §3.7 step 7, §4.6):** `rename UserResponse` of `src/Http/UserResponse.php` on a clone of a Symfony project of 1,100 PHP files without `vendor`: 5 edits in 3 files, 8 to 12 s before, now 1.4 to 2.3 s with the daemon cold (node's start varies) and 0.14 s warm; renaming back left `git diff` empty; `references` of it 0.02 s, `diagnostics` of a file 0.01 s when diagnosed and 1.1 s when cold, `insert` of a line 0.11 to 0.26 s. Where the time went (a timeline from a log of every message to and from the server): node's start 0.3 to 1.2 s; `initialize` 0.1 s; an index run of 0.3 s when a file changed since the stored index and none otherwise, which waited the fixed 5 s; 1 s of quiet after `indexingEnded`; the state before the write 1.3 s and the one after it 1.2 s, one push 1 s after each file's `didChange` and a use site's again later; the scan for the old name 0.1 s. Now: half a second after the "Searching … for files to index." line when no run comes, no quiet after a run, the files opened together and diagnosed by one `didSave` (7 to 90 ms), the scan on its own thread. `rename PARSER` of `BaseParser` (194 edits in 45 files): 1.5 s with the daemon cold, "no new errors in 20 files (intelephense)" and "diagnostics of 25 files were not checked (a rename checks at most 20 files)". A new error is still reported: `insert` of `new TocapuClassThatDoesNotExist();` after the class, "1 new error (intelephense): 12: Undefined type …", 0.11 s. A file restored by another program: after `git checkout` of the three files, `references` 4 in 2 files (0.05 s) and the rename again 5 edits in 3 files (0.30 s); before the outline request followed the change, 0 references and a rename of 1 edit that left the old name in 4 lines (listed by the scan). The other servers unchanged on the same day: Swift rename 6.9 s cold and 1.9 s warm, Dart 2.5 s cold and 1.6 s warm, Bash 2.0 s. **Not verified:** a project whose index search takes longer than the 500 ms (a cross-file request could then run before the index run; 1,100 files took 29 ms). The two other open points of that day, a file whose diagnostics Intelephense dropped from its store of 50 and a use site diagnosed before the declaring file, are the entry "PHP: no false errors after a rename" below.

**PHP: a renamed class-like's file moves with it, and a member's rename lists possible uses (2026-12-22, macOS; Intelephense 1.14.4; §3.3 b, §3.7 steps 6 to 9, §3.8, §4.6):** on a clone of a Symfony project of 1,100 PHP files (`git clone --shared`, no `vendor`) with the daemon cold on a fresh home. `rename UserResponse` of `src/Http/UserResponse.php`: 5 edits in 3 files in 1.2 s with the line `file: src/Http/UserResponse.php → src/Http/UserResponseZz.php`; `replace_symbol` on the new path in the same session, without a new read, worked; `rename` back 0.3 s; `git status` empty; `php -l` clean on the three files. `SiteList` (12 edits in 4 files, moved; `references` of it from the new path 9 in 3 files), `SearchResponse` (4 edits in 3 files) and `ProfileController` (5 edits in 3 files; `references` 4 in 2 files) each moved and back, `git status` empty and `php -l` clean (PHP 8.4 reports the original code's implicitly nullable parameters as deprecated, which is no syntax error). The file of the new name existing: `UserResponse` → `CouldNotRunQuery` in the same folder was refused with "the file would be renamed to …/CouldNotRunQuery.php, which exists already; nothing was changed", `git status` empty. A failure in the middle: with `SearchNumberController.php` locked (`chflags uchg`) the text written before it was put back and the answer ended "restored: src/AppBundle/Controller/CommentController.php"; with the language server killed right after the file's rename, the file was back under its old name with its old text and the answer ended "restored: src/Http/UserResponse.php, src/AppBundle/Controller/SearchNumberController.php, src/AppBundle/Controller/CommentController.php"; `git status` empty after each. `SiteList/parse` → `parseZz`: 31 edits in 31 files in 0.8 s, "possible uses left, the type is unknown (31 lines, not edited):" starting with `src/Command/ParseCommand.php:216  $parserResult = $parser->parse(`, then `$phoneNumberUtil->parse(` and `PhoneNumber::parse(` of libraries that are not installed, "and 11 more"; in a fixture of three classes the definition filter left out `$this->tocM(1)` (another class's method) and listed `$a->tocM(2)` of an untyped parameter and `call_user_func([$a, 'tocM'])`. Seen once, not at will: in a daemon that had opened more than 64 documents (a rename of 31 files among them), `diagnostics` of `ProfileController` answered "no errors or warnings" and the two renames after it "65 new errors", the file's 65 errors from the missing `vendor`. The cause, found since: not the empty "clear" push of a closed document (§3.5), which comes within 10 ms, but the empty `isClear` push by which Intelephense drops the oldest of its 50 stored diagnoses, taken for a diagnosis; the entry "PHP: no false errors after a rename" below.

**PHP: no false errors after a rename (2026-12-22, macOS; Intelephense 1.14.4; §3.5, §3.6, §3.7 step 7, §4.6):** on a clone of a Symfony project without `vendor` with the daemon cold on a fresh home. Before: `rename PARSER` → `PARSER_ZZ` of a class constant (194 edits in 45 files) ended "17 new errors: … Undefined class constant 'PARSER_ZZ'", and `diagnostics` of the use file, 1 s later and again later, showed the 17 among its errors; `rename parse` → `parseZz` of a method overridden in 30 classes (31 edits in 31 files) ended "… does not implement method 'parse'". Cause, read in Intelephense's source and followed with a raw client: a `didChange` parses the new text but reads no symbols; the one `didSave` diagnoses every open document in the order it opened them, each against the symbols the server holds of the others; and a diagnosis it holds is returned, not made again, by a save. Now: after the `didChange`s, an outline request for every open document whose symbols were not read since its text was sent, then the one `didSave`, for the state before the write and the one after it; a stored push counts only while no text, file change or symbol re-read came after it, else the file's text is sent again unchanged and it is saved. Measured: the constant rename 1.0 s cold and 0.3 to 0.4 s warm, "no new errors in 20 files (intelephense)", there and back, and `diagnostics` of the use file afterwards with its 8 old errors only (0.1 s); the method rename 0.3 to 0.5 s warm, twelve times in a row "no new errors in 20 files"; four classes with their files moved 0.4 to 0.7 s warm. `replace_symbol` of a class in A.php to a class of another name: `diagnostics` of an open B.php that uses it, diagnosed clean before, reports the 2 "Undefined type" lines (97 errors, 0.1 s) and, the class put back, its 95 old errors only (0.2 s); a file never opened reports them too (791 errors against 790, 0.3 s). `insert` into B.php of a call to a method A.php lacks: "1 new error … Undefined method 'onlyQq'" and `diagnostics` of B.php 96 errors; after A.php gained the method, 95 again. A rename that really introduces an error still reports it: the method renamed onto the name of one of its parent's methods, which has another signature (31 edits in 31 files, 1.7 s), "19 new errors" ("… is not compatible with method …", "Duplicate symbol declaration"). **Not verified:** a project with `vendor`, where the server's store of 50 diagnoses is filled by other files sooner; the licensed Intelephense.

**Not run at all**
1. **Python.** No Python language server was probed. All of §4.4, the Python rows of §1.5, §3.5 and §3.6, and the claim that pyright waits for the `workspace/configuration` answer are from reading source. (Step 3.)
2. **macOS.** Every measurement and probe was on Windows 11. The daemon start through `setsid`, the socket path and peer check, the environment of a Dock-started agent, quarantine and signing of the binary are from documentation and general knowledge. (Steps 0, 6, 7.)
3. **The agents themselves.** How each agent kills an MCP server, what working directory and environment it gives one, its timeouts and its handling of `server/discover` and `instructions` were read from the agents' code and documentation by a research pass, not observed. The Windows survival test used stand-ins: a Job Object without breakaway, and `taskkill /T /F` (Claude Code first closes standard input and kills the tree 300 ms later). Whether the WMI start opens a console window, and whether PowerShell can load its CIM module under Codex's filtered environment, were not observed. (Step 1.)
4. **Current server versions.** The probes used rust-analyzer 1.100.0 (current), gopls 0.23.0 (current: 0.25.0), typescript-language-server 5.1.3 (current: 6.1.0). TypeScript 7's native server, vtsls, ty and pyrefly were not run. (Step 3.)
5. **Large projects.** The probes used fixtures of a few files. Loading times, memory, the walk of §3.5 and the JSON parser on megabyte answers are unmeasured on anything large. (§8.2.)

**Read, not tested**
6. `std::fs::rename` over a file that another process holds open on Windows: that it fails with error 5 or 32 and succeeds on retry (§3.4). The related fact, that a *running executable* can be renamed but not replaced, was tested (Appendix B).
7. That a named pipe's default security descriptor admits other users, and that the descriptor of §6.2 keeps them out. (C9.)
8. That WMI and PowerShell are available under the policies of a managed machine; that security software does not object to a process started this way.
9. (Settled: it does not, §6.4.)
10. gopls on files excluded by build tags (§4.3); rust-analyzer's handling of a workspace root above the session root (§1.4).
11. The size of the dependency tree in §5.1 (an estimate; nothing was built), and the line counts estimated for hand-written code.
12. `std::env::home_dir` returning the profile directory when the environment has neither `HOME` nor `USERPROFILE` (documented behaviour; not tried under Codex's filtered environment).
13. That every server exits when its standard input closes, on both systems, including the children it started (§1.5). On Windows the Job Object makes this moot; on macOS it is relied on if the daemon is killed.
14. The numbers marked *(tune)*: all of them.

17. Whether typescript-language-server with `useSyntaxServer: "never"` still answers an outline before the project is loaded (§1.5); whether opening one file per `tsconfig.json` makes `workspace/symbol` cover a monorepo (§2.2). (Step 3.)
18. That `RUSTUP_AUTO_INSTALL=0` keeps `rustup which` from downloading a toolchain (§4.1).
19. That a rename computed by a server from an out-of-date copy of a closed file happens in practice; it is reasoned from the measured delays of the servers' file watching, and §3.7 step 4 guards against it either way. (C6.)
20. The baseline numbers M1 to M5 as such: they were handed to this document, not re-run for it. (Step 0.)

**Known and accepted**
15. Serena line references are to the tag `v2.1.0`; the changelog lines were re-read for this document, the code lines were read once.
16. Other servers' source was read on their default branches on 2026-12-14, not at the tags of the versions named.

---

## Appendix A. Licence: what may be taken from Serena

Serena's `LICENSE` (S `LICENSE:1-84`) splits the repository:

| Part | Licence | For this project |
|---|---|---|
| `src/solidlsp/`, `test/solidlsp/`, `test/resources/` (SolidLSP, the language-server layer) | MIT, copyright Oraios AI; some protocol-handler files derived from OLSP (MIT) | Could be copied with its notice. **Nothing is**: it is Python built around a different shape. Its settings and quirks per server are facts, cited here by file and line |
| `src/serena/`, `src/interprompt/`, scripts, documentation, everything else | GPL-3.0-or-later (the last fully MIT release was v1.7.0, tag `mit-final`) | **Ideas only.** No code, no prompt text, no tool description is copied or translated. Where this document cites these files it names a behaviour or a recorded bug, and the design here is written from the behaviour |

The tool descriptions of §2.4 were written for this document. Tool and parameter names that coincide with Serena's (`find_symbol`, `name`, `path`) are the plain words for the things.

## Appendix B. Probe results

Windows 11, 2026-12-14. A throwaway client (Python, kept outside the repository) offering `positionEncodings: ["utf-8", "utf-16"]`, hierarchical symbols, `documentChanges`, work-done progress and versioned diagnostics, against fixtures of a few files per language.

| | rust-analyzer 1.100.0 | gopls 0.23.0 (Go 1.26.1) | typescript-language-server 5.1.3 (TypeScript 5.9.3, Node 22.22.2) |
|---|---|---|---|
| `initialize` answered after | 0.24 s | 0.16 s | 0.31 s |
| Position encoding chosen | UTF-8 | none stated (UTF-16) | none stated (UTF-16, confirmed with `é𝄞`) |
| Outline after `didOpen` | 0.03 s, before loading ends | waits for package load: 2.9 s cold, about 1 s warm | 0.74 s after start, before loading ends (default options); symbols in alphabetical order |
| Loaded after (tiny project) | 21.8 s cold, 1.7 s warm (`quiescent`) | progress "Setting up workspace" ends | progress "Initializing JS/TS language features" ends |
| `references` before loaded | `[]` at once, no error | waits, then correct | default options: `[]` or partial. `useSyntaxServer: "never"`: waits 0.94 s, complete |
| `workspace/symbol` | functions and types, with container | names like `Server.Start`, container is the package | error "No Project." unless a file is open |
| Range: doc comment | included | excluded | excluded |
| Range: leading keyword | included (`pub`, attributes too) | `func` included; `type`, `var`, `const` excluded | `export` included for function, class, interface, type, enum; `export const` excluded for variables |
| Range: trailing `;` or `,` | `;` included; field's `,` excluded | none | variable's `;` excluded |
| Containers and methods | `impl Foo`, `impl Greet for Foo` as symbols | methods top-level: `(*Server).Start` | class members nested; overloads as separate same-named symbols |
| Rename answer | `documentChanges`, versioned | `documentChanges`, versioned; edits the doc comment too | `changes`, although `documentChanges` was offered |
| URI of a `C:` path | `file:///c:/…` | `file:///C:/…` | `file:///c%3A/…` |
| Diagnostics pull | yes: type error 3.05 s first time, syntax error 0.02 s; no build | not advertised | error `-32601` |
| Diagnostics push | with version | with version, under 1 s | no version; up to three pushes at about 0.4, 1.2, 1.3 s |
| Sees a closed file change on disk | `files.watcher: "server"`: within 2.5 s. `"client"`: when told, after some ms | no; registers `didChangeWatchedFiles` | yes, within 1.5 s |
| Requests it sends the client | `window/workDoneProgress/create`, `client/registerCapability` | those and `workspace/configuration` | `workspace/configuration`, `window/workDoneProgress/create` |
| `shutdown`, `exit` | exit code 0 | exit code 0 | exit code 0 |

**Process tests** (Windows 11, same day; stand-in processes, not real agents):

| A background process started from the front by | Front's Job Object (kill on close, no breakaway) is closed | `taskkill /PID <front> /T /F` |
|---|---|---|
| a detached child (`DETACHED_PROCESS`, new process group) | dies | dies |
| the same with `CREATE_BREAKAWAY_FROM_JOB` | cannot be started: error 5 | cannot be started: error 5 |
| an intermediate process that starts it and exits | dies | **survives** |
| WMI `Win32_Process.Create` | **survives** | **survives** |

Starting through WMI from `powershell.exe` took 0.27 to 0.30 s (three runs).

| With a running `.exe` | Result |
|---|---|
| overwrite it in place, delete it, or rename another file over it | refused (error 5) |
| rename it aside, then put a new file at its name | works; the old process keeps running |
| delete the renamed old file | refused while it runs, works after it exits |

## Appendix C. Serena's recorded failures, and where each is handled

Serena's changelog is a list of the ways this kind of tool breaks in real use. The classes that apply to seven tools and four languages, and the section that answers each:

| Class (examples in S `CHANGELOG.md`) | Here |
|---|---|
| The range a server reports is not the text a person means: `:577-581` (gopls keyword), `:969`, `:255-260`, `:1160` | §3.1, §3.2: one symbol text, read and replaced alike; C1 |
| Answers that are empty or partial because the server had not loaded: `:296-299`, `:350-354`, `:503-509`, `:708-710`, `:925` | §1.5: two readiness levels, never answer early; P2, C5 |
| The server's copy of a file is stale: `:486-492`, `:564-567` | §3.3 (a), §3.5; C6 |
| Symbol caches wrong or stale: `:261-264`, `:364-367`, `:378-380`, `:562-563` | No disk cache (§3.2) |
| Line endings, end of file, whitespace, indentation: `:93-95`, `:549-559`, `:662-669`, `:1135-1136`, `:1157-1160` | §3.4; C10 |
| Writes that could leave a half-written file: `:171-176` | §3.4 atomic replace; C8 |
| Edits against content that changed: `:156-157` | §3.3 (b) |
| Wrong project bound to a session, activation: `:674-678`, `:651-652`, `:984`, `:1156` | §1.4: no activation |
| Two instances overwriting shared state: `:82-86` | one daemon; one lock per edited file, and per project for a rename; C7 |
| Leaked, orphaned or hung processes, calls that never return: `:100-101`, `:127-130`, `:406-407`, `:510-511`, `:1180-1181` | §1.5: job or process group, deadlines; C8 |
| Running code from the project unasked: `:29-33` | §4.2, §6.4 |
| Start-up broken by the shell, or child processes touching the MCP stream: `:1116-1117`, `:512-514` | §1.5: no shell, standard input closed for children; §4.0 for the environment |
| Bundled servers out of date: `:1066` | §4.0: no bundling, no downloads |
| Output too long, or in a form the agent cannot use: `:1043`, `:654-655`, `:897` | §2.3 |
| `ContentModified` treated as failure: `:603-607` | §4.0 retries |
| Scanning `node_modules` and virtual environments: `:1245-1247` | the walk and the rename check skip dependency directories (§3.5, §3.7) |

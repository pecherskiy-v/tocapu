<h1 align="center">tocapu</h1>

<p align="center">
  <img alt="Windows and macOS" src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS-0f766e?style=flat-square&labelColor=1c1917">
  <img alt="Written in Rust 1.100" src="https://img.shields.io/badge/Rust-1.100-0f766e?style=flat-square&logo=rust&logoColor=white&labelColor=1c1917">
  <img alt="No dependencies" src="https://img.shields.io/badge/dependencies-0-0f766e?style=flat-square&labelColor=1c1917">
  <img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%7C%20Apache--2.0-0f766e?style=flat-square&labelColor=1c1917">
  <a href="https://github.com/limeflash/tocapu/actions/workflows/ci.yml"><img alt="CI status" src="https://img.shields.io/github/actions/workflow/status/limeflash/tocapu/ci.yml?style=flat-square&label=CI&labelColor=1c1917"></a>
  <a href="https://github.com/limeflash/tocapu/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/limeflash/tocapu?style=flat-square&label=release&color=0f766e&labelColor=1c1917"></a>
</p>

<h3 align="center">Symbol-level code reading and editing for coding agents.</h3>

<p align="center">
  tocapu is an MCP server that lets Claude Code, Codex, OpenCode and Mistral Vibe read and change code by symbol
  instead of by line, through the language servers you already have. One Rust binary, no dependencies,
  one small daemon shared by every session.
</p>

<p align="center">
  <a href="#install"><ins>Install</ins></a> &nbsp;·&nbsp;
  <a href="#the-seven-tools"><ins>Tools</ins></a> &nbsp;·&nbsp;
  <a href="#compared-with-serena-210"><ins>Numbers</ins></a> &nbsp;·&nbsp;
  <a href="docs/DESIGN.md"><ins>Design</ins></a>
</p>

---

## Why

An agent that edits by line numbers and text search re-reads files, misses call sites and breaks code it did
not look at. A language server already knows where every symbol starts, ends and is used. tocapu puts that
behind seven small tools and keeps three promises:

- **What it showed is what it replaces.** A symbol is replaced only if the session has read its current text;
  a file that changed underneath is read again, never edited by old positions.
- **A file is never half-written,** and its line endings, byte-order mark and indentation stay as they were.
- **It costs almost nothing to keep around.** A session is a 1 MB process that starts in 0.01 s. The language
  servers live in one daemon and are shared: seven sessions on one project hold one rust-analyzer, not seven.

## Install

**Windows** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/limeflash/tocapu/main/install.ps1 | iex
```

**macOS:**

```sh
curl -fsSL https://raw.githubusercontent.com/limeflash/tocapu/main/install.sh | sh
```

Then, in a new terminal:

```sh
tocapu install     # adds the server to the agents found on this machine
tocapu doctor      # shows the language servers found, and the install command for any that is missing
```

The script downloads the latest [release](https://github.com/limeflash/tocapu/releases), checks it against
`SHA256SUMS` and puts `tocapu` in `~/.local/bin`. Running it again is the update, and it works while agent
sessions are open. `tocapu uninstall` removes the entries it added; nothing else in the agents' files is touched.
With a Rust toolchain: `cargo install --git https://github.com/limeflash/tocapu`.

> The macOS build is compiled, signed and tested by CI, but has not yet been used on a Mac by a person.
> Everything measured below was measured on Windows.

### Language servers

tocapu does not ship them; it finds the ones on your machine.

| Language | Server | Install |
|---|---|---|
| Rust | rust-analyzer | `rustup component add rust-analyzer` |
| Go | gopls | `go install golang.org/x/tools/gopls@latest` |
| TypeScript, JavaScript | typescript-language-server | `npm install -g typescript-language-server typescript@6` |
| Python | basedpyright or pyright | `uv tool install basedpyright` |
| TSX, JSX (React) | typescript-language-server | as TypeScript |
| Vue | vue-language-server, with typescript-language-server | `npm install -g @vue/language-server` |
| C, C++ | clangd | `winget install LLVM.LLVM`, `brew install llvm` |
| Kotlin | kotlin-lsp (JetBrains) | `brew install JetBrains/utils/kotlin-lsp`, or [its releases](https://github.com/Kotlin/kotlin-lsp) |
| Swift | sourcekit-lsp | comes with the [Swift toolchain](https://www.swift.org/install/); on macOS an Xcode or XcodeGen project, or loose files, gets an index tocapu builds with `swiftc` |
| PHP | Intelephense | `npm install -g intelephense` (the free version offers no rename; `rename` is built from its references, and a renamed class, interface, trait or enum takes its file with it) |
| Dart | the Dart analysis server (`dart language-server`) | comes with the [Flutter or Dart SDK](https://dart.dev/get-dart) |
| Bash | bash-language-server | `npm install -g bash-language-server` (diagnostics need [shellcheck](https://github.com/koalaman/shellcheck); a `source "$(dirname "$0")/…"` is not followed) |

`tocapu doctor` shows which ones it found. A server somewhere else is named in `~/.tocapu/config`
(`clangd = …`, `kotlin_server = …`, `sourcekit_lsp = …`, `vue_server = …`, `typescript_server = …`,
`php_server = …`, the npm package folder, `dart_server = …`, the `dart` executable,
`bash_server = …`, the npm package folder).

Opening a project with a language server runs some of its code, as opening it in an editor does: build
scripts and procedural macros (Rust), the build import (Kotlin, Swift). `rust.run_build_code = false` in the
config turns off build scripts, macros and `cargo check`; `cargo` itself still runs, and a program that the
project names in `.cargo/config.toml` (`rustc-wrapper`) with it.

Five things a project brings are not run unless the config says so, for all projects:

| Line in the config | Allows |
|---|---|
| `typescript.use_project = true` | the project's own TypeScript, and the Vue plugins its `tsconfig.json` names (`vueCompilerOptions.plugins`); without it their types are missing |
| `python.use_project = true` | the `python` of the project's `.venv`; without it tocapu reads the environment's files, and its libraries are found all the same |
| `rust.use_project_toolchain = true` | a toolchain inside the project that `rust-toolchain.toml` names by `path`; without it Rust calls there are refused |
| `dart.use_project_plugins = true` | the plugins the project's `analysis_options.yaml` names (`plugins:`, or the legacy `analyzer: plugins:`, directly or through `include:`), which the Dart analysis server runs, after fetching them from pub.dev or git when they are not paths; without it a project that names one, or whose options files tocapu cannot read in full, is refused, as the server has no way to analyse without its plugins (a Flutter project with `custom_lint` needs the line) |

Swift and C bring files that tell the language server how to compile, and these can name programs and
libraries to run. They are kept from it unless the config says so, for all projects:

| Line in the config | Allows |
|---|---|
| `swift.use_project_flags = true` | the compiler flags of a Swift project (`compile_commands.json`, `compile_flags.txt`, in a folder or its `build/`) and the settings in `.sourcekit-lsp/config.json`; without it Swift calls in a project that has them are refused (settings that run nothing, such as `backgroundIndexing`, are fine) |
| `swift.use_build_server = true` | the build server a Swift project names (`buildServer.json`, `.bsp/*.json`); without it Swift calls there are refused |
| `cpp.use_project_tools = true` | programs and libraries that the flags of a C or C++ project name; without it clangd reads the flags as always, but can start no program, and on macOS loads only libraries installed on the system. A script in place of clangd that starts other programs needs this line too |

A Swift package is a program itself: `Package.swift` and the flags, macros and plugins it names are run, as
Rust's build scripts are.

None of this is a sandbox for a repository you do not trust.

C and C++ need a `compile_commands.json`; without one clangd guesses and tocapu says so.
The first four languages went through the whole suite and the comparison below; the others through
the edit suite on one project each: [step9.md](bench/results/2026-12-15-windows/step9.md).

## The seven tools

| Tool | What it does |
|---|---|
| `symbols` | the outline of a file: every symbol with its kind and lines |
| `find_symbol` | a symbol by name path (`/impl Parser/next`), with its text when asked |
| `references` | every use of a symbol across the project, grouped by file |
| `replace_symbol` | replaces a symbol's whole text, then reports the errors the edit caused |
| `insert` | inserts code before or after a symbol, above its comments and attributes |
| `rename` | renames a symbol in every file that uses it; where the server offers no rename (PHP), from its references, and a class-like whose file carries its name takes the file with it (`Old.php` → `New.php`, all or nothing); after a PHP rename of a method, property or constant, the uses that may be left come first |
| `diagnostics` | the errors and warnings of a file |

The whole tool list is 4,103 characters, so it costs little in every session.

## How it works

```
agent session A ── stdio (MCP) ── tocapu mcp ─┐
agent session B ── stdio (MCP) ── tocapu mcp ─┼─ pipe ── tocapu daemon ─┬─ rust-analyzer
agent session C ── stdio (MCP) ── tocapu mcp ─┘                         ├─ gopls
                                                                        └─ typescript-language-server
```

- The **front** (`tocapu mcp`) is what an agent starts. It answers the handshake itself and forwards tool calls.
- The **daemon** is started by the first front and outlives the sessions. It owns the language servers, stops
  one after 30 idle minutes, restarts one that crashed, and exits 10 minutes after the last session.
- The daemon's pipe is created for your account only; a path outside the project is refused; nothing is written
  into the project directory.

`tocapu status` shows the daemon and its servers, `tocapu stop` and `tocapu restart` do what they say.
`tocapu --version` prints the build.
The reasons for every decision are in [docs/DESIGN.md](docs/DESIGN.md).

## Compared with Serena 2.1.0

[Serena](https://github.com/oraios/serena) is the tool this one was built to replace on the author's machine.
Every number below was taken on that machine (Windows 11, December 2026) by the harness in `bench/`, which
drives both tools over MCP. The raw reports are in
[bench/results/2026-12-14-windows](bench/results/2026-12-14-windows) (`step8.md` says where each number comes
from). Repositories, pinned by commit: Quipu and ripgrep (Rust), cobra (Go), zod (TypeScript), flask (Python).
Serena supports many more languages than tocapu does; the comparison covers the first four.

### Time and memory (a Rust project of about 50 files)

| | Serena | tocapu |
|---|---|---|
| Server start to the `initialize` answer | 3.29 s | 0.009 s |
| First outline of a file, nothing running | 2.64 s | 0.48 s |
| The same in a second session | 2.81 s | 0.003 s |
| Memory of one idle session | 96 MB | 1.0 MB |
| Seven sessions on one project, in all | 1,681 MB | 102 MB |
| `tools/list` | 21 tools, 25,186 characters | 7 tools, 4,103 characters |
| One call, server loaded: outline / find a symbol / references | 0.10 / 0.10-0.15 / 0.10-0.15 s | 0.003 / 0.003 / 0.011 s |
| Update while three sessions run | not run | 2.0 s, all sessions keep working (3 runs) |

### Correctness (passed / failed / refused)

| Task | Tool | Quipu | ripgrep | cobra | zod | flask |
|---|---|---|---|---|---|---|
| Replace a function body, 50 per repository | Serena | 50/0/0 | 50/0/0 | 50/0/0 | 50/0/0 | 50/0/0 |
| | tocapu | 50/0/0 | 50/0/0 | 50/0/0 | 50/0/0 | 50/0/0 |
| Insert before and after a symbol, 100 | Serena | 100/0/0 | 100/0/0 | 81/19/0 | 94/6/0 | 94/2/4 |
| | tocapu | 100/0/0 | 100/0/0 | 100/0/0 | 100/0/0 | 100/0/0 |
| Rename and rename back, 30 | Serena | 27/2/1 | 30/0/0 | 28/0/2 | 27/2/1 | 30/0/0 |
| | tocapu | 30/0/0 | 29/0/1 | 29/0/1 | 27/2/1 | 30/0/0 |
| References against a word search, 50 | Serena | 46/4/0 | 38/12/1 | 47/3/0 | 46/4/1 | 43/7/0 |
| | tocapu | 49/1/0 | 45/5/1 | 48/2/0 | 47/3/4 | 40/10/0 |
| A file changed by another program, 25 checks | Serena | 12/5 | 12/5 | 20/5 | 20/5 | 20/5 |
| | tocapu | 25/0 | 25/0 | 25/0 | 25/0 | 25/0 |
| Line endings, byte-order mark, tabs, non-ASCII | Serena | 10/60 | 10/60 | 9/54 | 7/54 | 10/50 |
| | tocapu | 70/0 | 70/0 | 54/0 | 48/0 | 60/0 |

What is behind the rows where the tools differ, each seen again by hand:

- **Line endings.** On Windows Serena writes every line of an edited file with CRLF: a file with 513 LF lines
  became 514 CRLF lines after one `replace_symbol_body`.
- **A file changed by another program.** Serena's rename then edited by the old positions: with three lines
  added on top of a file, renaming `text_of` turned `.read_to_end(` into `.text_of_zz_end(`, and renaming back
  left it so. None of 21 such round trips passed.
- **Insert.** Serena's `insert_before_symbol` puts the new code between a symbol and its comment in Go,
  TypeScript and Python (27 of 300).
- **Rename.** On Quipu two of Serena's renames never answered (240 s limit), and every later call of that
  session timed out too. Both tools fail the same two zod symbols: the TypeScript server renames unrelated
  built-in members.
- **References** is where tocapu is behind on one language: flask, 40 of 50 against 43. The samples differ per
  tool, and the word-search oracle cannot pass Python fully for either.

Only tocapu has a daemon, so these have no Serena column: two sessions editing one file at the same moment
(40 of 40), a killed language server or daemon (140 of 140 rounds without a half-written file), paths outside
the project (16 of 16 refused).

### Not measured

macOS, for both tools. OpenCode. Serena through the read-and-write-back task on Go and Python. First
cross-file call against completeness, daemon overhead, and three more performance rows of the design.

## Status

Version 0.2: used on one machine, by its author. Only the languages in the table above. Things known and not closed
are listed at the end of each `step*.md` in the results directory and in §11 of the design.

## Build

```sh
cargo build --release        # Rust 1.100, standard library only
cargo test --release
```

`bench/` is the measurement harness (`tocapu-bench`); it needs the pinned repositories and both tools.

## License

MIT or Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).

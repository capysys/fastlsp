# Changelog

All notable changes to `fastlsp` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

A repository can no longer choose which programs run, and neither the daemon nor language servers see the secrets of your shell. [docs/SECURITY.md](docs/SECURITY.md) now names a test for every claim. The daemon that all of your shells and agents share no longer mixes up their environments, notices every change and replaces language servers that hang. For Rust, `check` now runs Cargo itself.

### Upgrading

- If you relied on language servers, the TypeScript version or the Python environment of your projects, add the projects to `trusted_workspaces` in your `config.toml`. [Configuration](docs/CONFIGURATION.md#trusted-workspaces) explains how. Until then, fastlsp uses the servers on your `PATH`, and a check is `partial` if this can change its result.
- If a build script or private registry needs a token from the environment, add the name of the variable to `pass_env`.
- Entries of `allowlisted_binaries` have to be absolute paths. Relative ones are now an error.
- Run `fastlsp stop` after changing `config.toml`.
- If your language servers need more than three quarters of the memory of the machine, set `FASTLSP_MAX_MEMORY_MB`.

### Added

- `trusted_workspaces` in `config.toml` lists the directories whose own tools may run, and `pass_env` further environment variables for language servers.
- `fastlsp doctor` names servers of the project that are not run, and mistakes in `config.toml` and `fastlsp.toml`. For each language, it shows which program runs for the current directory and where it was found, and whether the `fastlsp` on your `PATH` and the running daemon are the binary you called.
- `fastlsp hook` gives up after 40 seconds, says that there is no verdict and exits with 3. `--max-wait` changes the time.
- The scope of a Rust file names the package that was compiled, in JSON as `scope.package`.
- `FASTLSP_MAX_MEMORY_MB` limits the memory of all language servers together. The default is three quarters of the physical memory. Unused servers are stopped first, and if that is not enough, the largest one in use.
- `FASTLSP_REQUEST_TIMEOUT_SECS` sets after how many seconds a call fails, 120 by default. Before, there was no limit for a call as a whole.
- `fastlsp status --json` contains `max_memory_bytes` and `request_timeout_secs`.
- Releases attest `SHA256SUMS.txt` as well as the archives, and the workflow verifies all attestations before it publishes a release.

### Changed

- For Rust, `check` and `hook` run `cargo check --all-targets` for the package of the file, or for the workspace if you check a directory. They no longer need `rust-analyzer` or wait until it has loaded the project. Errors in packages that use the changed one are only found by checking a directory.
- Unknown keys in `fastlsp.toml` are errors that name the key and those expected. Before, a typing mistake was ignored. Checking a directory reads the file of every Rust package in it.
- `check` skips files above 16 MiB and links that leave the workspace, and is `partial` then.
- `impact` and `context` show the location but not the code of references and definitions outside of the workspace.
- Outside of a git repository, tools are only looked for in the project itself and no longer in the directories above it.
- Calls get a language server with the toolchain and the toolchain variables of the process that makes them. Before, all used those of the process that had started the daemon or the server. Calls with the same toolchain still share a server.
- Concurrent calls of a client share one connection to the daemon instead of opening one each.
- A linked worktree inside of the main checkout is no longer part of a check of the main checkout.
- The daemon looks at the memory use every 5 seconds instead of every 15.

### Fixed

- A Rust file that no crate contains, or that a `cfg` leaves out, is `partial` whatever `rust-analyzer` says about it, and so is a directory with such a file. Each compiler error is listed once.
- On macOS, a deleted file could stay known to the language server if it had been changed just before.
- `fastlsp install` overwrote the backup of an earlier run and sorted the keys of JSON files. Backups are now kept, and `--uninstall` brings back the original bytes if nothing else has changed. It only deletes files that `install` has created.
- On Windows, changes were lost without notice if many files changed at once, and results could then describe old files. Of 3,000 changes in a test, 2,998 went missing.
- A renamed file was reported to the language server as changed instead of deleted, and files in a directory that was moved into the project or out of it were not reported at all.
- A language server that hung stayed in use, so that every further call timed out as well. It is now replaced, and so is one that no longer reads its input, for which calls used to wait without end.
- Cancelled calls, and those of a client that has ended, went on in the language server.
- `fastlsp stop` and updates made calls of other clients fail. They are now sent again to the next daemon.
- Edits in a worktree inside of the main checkout were reported to the language server of the main checkout.

### Security

- Language servers in `node_modules/.bin`, `.venv`, `venv` and `.conda` ran without being asked for, and so did those in directories of the workspace that are on `PATH`. They now need `trusted_workspaces`, and so do the TypeScript version and the Python interpreter of the project, which servers on `PATH` used to load, and a `cargo` in the workspace.
- The daemon and language servers inherited all environment variables, including tokens, keys, passwords and SSH variables. They now only get those known to be needed.
- The daemon accepted requests without a workspace and then read any file. It now rejects them.
- On Windows, a path or link to a network share could make fastlsp sign in to a foreign server, and so could the `binary` in a `fastlsp.toml`. Such paths, and those of devices, are now rejected without being opened.
- A repository could name a link to a binary in `allowlisted_binaries`. The binary then started from the directory of the repository, where a launcher could find other files than its own.
- Without a home directory, fastlsp took a `fastlsp-config.toml` in the current directory for the configuration of the user.
- Variables such as `VIRTUAL_ENV`, `PYTHONHOME` and `LD_LIBRARY_PATH` could make language servers load code from the workspace. Paths in an untrusted workspace are now removed from them.
- `impact` and `context` could quote files outside of the workspace, and `fastlsp.toml` or `tsconfig.json` could be links to files elsewhere.
- Files of any size were read into memory.
- On Linux and macOS, fastlsp no longer uses a socket directory that it cannot make private.
- `cargo deny` bans libraries for network access, `cargo audit` runs as a CI job of its own, and workflows pin all actions to commits.

## [0.7.2] - 2026-12-26

`check` and `hook` now say how far a result can be relied on. `scripts/truth-harness.mjs` found no false clean, no missed error and no false alarm in 300 runs on broken code and 300 on working code for each of Rust, TypeScript and Python, on Windows 11 and on macOS 26.6.2 (arm64). Its regressions pass on both systems, and CI passes on Linux, macOS, Windows x64 and Windows arm64. The harness does not cover Go.

### Added

- Every result of `check` and `hook` states its status, `complete`, `partial`, `stale` or `unavailable`, and the scope it covers. Only `complete` is ever called clean. JSON output has the fields `status`, `reason` and `scope`.
- `check` mentions errors in other files of a Rust workspace, such as callers of a changed function. JSON output has `errors_elsewhere` and `first_error_elsewhere`.
- `scripts/truth-harness.mjs` compares `check` and `hook` with `cargo check`, `tsc` and `pyright`, by class of error, and repeats situations that once led to a false clean.

### Changed

- `check` exits with 0 for `complete`, 3 for `partial` and `stale`, and 1 for `unavailable`. Errors in the code still exit with 0.
- `hook` always prints a line with its status and uses the same exit codes. Before, it was silent and exited with 0 when the check was incomplete or failed, or the file was not supported.
- For Rust, every `check` waits for a compiler run that began after the call. A repeated check of an unchanged file therefore takes longer than before.
- Results of TypeScript servers that only push diagnostics are `partial`, because such servers do not say when they are done. `vtsls` and `typescript-language-server` are not affected.
- The rules block of `install --with-rules` explains the statuses, and no longer calls diagnostics instant or a replacement for the project's own checker. `--with-rules` has to be run again to update it.

### Fixed

- `check` and `hook` no longer report a Rust file as clean when `rust-analyzer` has answered with its own hints but the compiler has not run yet.
- `check` on a directory checks all of its source files. Before, it opened only one file for TypeScript, JavaScript and Python.
- A broken `Cargo.toml`, `tsconfig.json` (including the files it extends) or Pyright configuration is reported instead of being ignored.
- Compiler errors without a location in the project make a Rust result `partial` instead of being dropped.
- Python and Go files are analyzed again after a change in a file they import.
- A Rust check never uses a compiler run that began before the latest edit was read, and a check starts over if a source file changes before it is done.
- In a Cargo workspace outside of a git repository, `check` on a directory reports the errors of all packages instead of only the first one.
- Edits that keep the size and modification time of a file are noticed. This includes files that a checked TypeScript or JavaScript file imports, for which `tsserver` relies on the modification time on macOS.
- When the path of the Unix socket is too long, `check` and `hook` say so at once and are `unavailable`, instead of waiting for a daemon that cannot start. `XDG_RUNTIME_DIR` can be set to a shorter directory.
- With `vtsls`, the end of a TypeScript or JavaScript file that became shorter no longer stays in effect. It could cause errors that do not exist, and hide that a function still in use was deleted.
- An edit of a `tsconfig.json` or `jsconfig.json` restarts the TypeScript server, which could otherwise keep an old or unfinished version of a file that it extends. After edits of other JSON files, a check gives the server half a second to notice them.
- Compiler errors without a location are no longer missed when the log of `rust-analyzer` arrives late.
- Changes below directories named `build` or `dist` are noticed if the project itself is inside of such a directory, and for Rust, Go, Python and TypeScript sources also inside the project.
- The end-to-end tests no longer stop the daemon of the user.

## [0.7.1] - 2026-12-25

### Changed

- The README shows the MCP Registry name `mcp-name: io.github.capysys/fastlsp` as visible text, so the crates.io package can be verified by the Official MCP Registry.
- `server.json` describes the crates.io package `fastlsp` and how to start the MCP server (`fastlsp mcp`).

## [0.7.0] - 2026-12-25

### Added

- `impact` starts with the number of references per file and accepts `--summary-only`, `--path-filter`, `--exclude`, `--limit` and `--offset`. The MCP tool has the same options.
- `impact` ends with a note when the nearest `tsconfig.json` has an empty `files` list or project references next to other `tsconfig.*.json` files, because references in the files of those configurations may be missing. The note names them, and JSON output contains it in `notes`.
- `check`, `impact`, `context` and `outline` end with `[warning: language server still indexing — results may be incomplete; retry in a moment]` when the server did not finish loading the project in time. The CLI then exits with code 3, and JSON output contains `"indexing": true`.
- `FASTLSP_INDEXING_TIMEOUT_SECS` sets how long requests wait for a server to load a project.
- `daemon --status --json` reports the path of each running language server, and `doctor` tells where it found each server.
- `AGENTS.md`, `ARCHITECTURE.md`, `CODE_OF_CONDUCT.md`, `llms.txt`, and a reusable agent skill in `skills/fastlsp/SKILL.md`.
- CI checks the minimum supported Rust version (1.85), and dependencies for known vulnerabilities, licenses and sources (`deny.toml`).
- `docs/BENCHMARKS.md` with measurements of 0.7.0 on four repositories, and `scripts/bench-v070.mjs` to reproduce them.
- `scripts/verify-gopls.mjs`, which checks fastlsp end to end with a real `gopls`.
- `fastlsp status [--json]`, the same as `daemon --status`. The text also lists each language server with its memory use.
- `FASTLSP_MAX_SERVERS` sets how many language servers stay warm (1 to 64).
- `doctor` and the error for a missing language server show the command that installs it.
- The MCP server supports `notifications/cancelled`.

### Changed

- `impact` lists production code before documentation, tests, examples, benchmarks and third-party code.
- `impact` and `context` look a symbol up among the document symbols of the language server before they search the text of the file. A symbol whose name only differs in case is found as well, and the output shows its actual name.
- The first requests to a server wait until it has loaded the project: up to 30 seconds for Rust, 20 for Go and 15 for TypeScript, JavaScript and Python. Loading is followed through `$/progress`, the `quiescent` status of `rust-analyzer` and the source scan of Pyright. Requests to a loaded server do not wait.
- `check` requests the diagnostics of `typescript-language-server` and `vtsls` directly from `tsserver`, and waits for the report of Pyright and BasedPyright on the current content of the file.
- Reference searches may take up to 45 seconds instead of 20.
- The descriptions of the MCP tools say when each one is a better choice than text search or a shell build. The schema of all four tools takes about 369 tokens.
- `fastlsp ui` has the look of the website, works on narrow screens, and does not color agents by name anymore. It still loads nothing from the network. The Windows icon shows the current logo. Other pages can no longer embed the dashboard in a frame.
- The crate no longer contains the website, media and other files that are not needed to build it.
- `SECURITY.md` lists the supported versions, and states that servers installed inside a repository are used before those on `PATH`.
- `server.json` no longer refers to a crates.io package, because fastlsp is not published there yet.
- Six language servers stay warm instead of three, so the packages of a monorepo no longer replace each other all the time. A server is never evicted while it works on a request.
- The MCP server runs tool calls concurrently. A slow call no longer delays `ping` or other calls.
- MCP tool arguments of the wrong type are rejected with `-32602` instead of being ignored.
- The 2 GiB memory limit and the memory in `status` cover all processes of a language server. Before, only the first one counted, which is a small launcher for many installations of Pyright and TypeScript servers.
- `check` on a directory skips source files that are not UTF-8 text, and says how many. JSON output has the count in `skipped_files`.
- Error messages name the file that was not found, and no longer contain `daemon error (-32000):` or the Windows path prefix `\\?\`.

### Removed

- `assets/demo-bench.gif`, which nothing displayed anymore.

### Fixed

- `impact` and `context` no longer pick a word in a comment or string when the name of the symbol also occurs there, which made `impact` report no references. Methods and properties of TypeScript and JavaScript classes and interfaces are recognized as declarations.
- `impact` no longer returns no references, or only those of one file, while `rust-analyzer`, Pyright, BasedPyright, `vtsls` or `typescript-language-server` is still loading the project.
- The first `check` of a TypeScript file no longer reports `No diagnostics.` when the server has only finished its syntax check.
- `outline` no longer reports an empty file while the server is starting.
- Language servers are found on the `PATH` of the client that sends a request, not only on that of the process that happened to start the daemon.
- Servers installed at the root of a monorepo (`.venv`, `venv`, `.conda`, `node_modules/.bin`) are found from its packages, and `doctor` looks in the same places as the daemon.
- `check` no longer reports the diagnostics of the previous content of a Python file right after an edit, while Pyright or BasedPyright is still analyzing the project.
- On Windows, a language server that crashes or is stopped no longer takes other servers with it, and no longer leaves child processes such as `node.exe` behind.
- The MCP server no longer exits when it receives a line that is not valid UTF-8. It answers with the error `-32700`.
- One file that is not UTF-8 text no longer makes `check` on its directory fail.
- A missing file in a workspace that is reached through a link, such as `/tmp` on macOS, is reported as not found instead of as a violation of the security policy. A missing file behind a broken link that leads out of the workspace is now rejected as one.
- On Linux and macOS, child processes of a language server that ignore `SIGTERM` are killed when the server crashes or exits.
- `status --json` shows the workspace of each language server without the Windows path prefix `\\?\`.

## [0.6.0] - 2026-12-24

### Added

- `fastlsp check` reports `Server is still indexing; diagnostics not ready yet.` instead of `No diagnostics.` when the server has not analyzed the file yet, and exposes an `indexing` field in its JSON output.
- `workspace/diagnostic/refresh` is answered, and `check` pulls again so that it never returns a report the server has withdrawn.

### Changed

- `check` waits for the server's own notifications instead of a fixed 80 ms delay, so results always belong to the latest edit when the server reports in time.
- Checking a single file returns only that file's diagnostics, and checking a directory leaves out files outside the workspace, such as standard library sources.
- Only a strictly newer client replaces a running daemon. An older binary is served by a newer daemon that speaks the same protocol instead of restarting it.
- Workspaces are independent: a language server that starts slowly or answers slowly no longer delays other workspaces, `daemon --status` or the idle watchdog. Concurrent first calls start one server, and a failed start can be retried at once.
- The MCP server keeps one connection to the daemon, reconnects when the daemon was replaced, and the daemon answers requests on a connection as they finish.
- Recording a call appends one line to a journal instead of rewriting and flushing `stats.json`. The journal is merged into the unchanged ledger format when it grows.
- TypeScript and JavaScript files in one project share a language server.
- The search for a project manifest stops at the root of the git repository.
- `outline` lists at most 200 symbols, omits the innermost ones first, and says how many were left out.
- At most 128 documents stay open per language server. The least recently used one is closed and its diagnostics are dropped.
- Allowlisted binaries with a known server name receive that server's default arguments, such as `--stdio`.
- `workspace/configuration` is answered per requested section, including dotted paths.
- The daemon and statistics code is organized into focused modules, and daemon and IPC failures are typed errors. Messages, the IPC protocol and the stored statistics are unchanged.

### Fixed

- `check` no longer reports a file as clean when `rust-analyzer` withdraws its diagnostics because `cargo check` runs again, as it does right after a cold start. It waits for the new results or reports that the server is still indexing.
- An empty pull response no longer erases pushed diagnostics, such as `cargo check` errors from `rust-analyzer`. Edited files are also reported as saved, so those errors are refreshed after each edit. Opening a file is not reported as a save.
- File watching and diagnostics for files outside the workspace use bounded memory. When too many changes arrive at once, the server is restarted instead of missing some.
- On Windows, servers installed by npm, pnpm or yarn as `.cmd` files are started through Node.js directly, without a command interpreter.
- Requests that the daemon rejects are reported once instead of being sent again.
- Servers that reject `textDocument/diagnostic` are asked only once per session.
- A language server that exits is detected immediately and replaced. Its cached diagnostics are never served, its pending requests fail at once, and `daemon --status` no longer lists it.
- Edits that could not be delivered to the server are sent again, and files deleted from disk are closed and their diagnostics removed.
- Every language server replaced after a branch switch or evicted for capacity is shut down.
- On Unix, the background daemon no longer receives Ctrl-C from the terminal that started it, shuts down cleanly on `SIGTERM` and `SIGHUP`, and never takes over the socket of a running daemon. On Linux, language servers end when the daemon is killed.

## [0.5.0] - 2026-12-24

### Added

- **`fastlsp update`**: installs the latest GitHub release for the current platform after verifying it against `SHA256SUMS.txt`, stops the running daemon, and swaps the binary atomically with rollback on failure. `fastlsp update --check` only reports whether an update is available. Homebrew installs are directed to `brew upgrade capysys/tap/fastlsp`.
- **Passive update notice** in `fastlsp doctor` and the `fastlsp ui` header, checked at most once every 24 hours. Set `FASTLSP_NO_UPDATE_CHECK=1` to disable it.
- **`fastlsp stop`**: alias for `fastlsp daemon --stop`.

### Changed

- `fastlsp daemon --stop` now reports a daemon left over from another version as stopped instead of not running.

## [0.4.0] - 2026-12-24

### Added

- **Reproducible Whole-Task Benchmark Suite (`bench/whole_task.sh` & `bench/whole_task.ps1`)**:
  - Measures 10 consecutive realistic agent coding cycles (`check` + `outline` + `impact`) against baseline CLI checkers + full-file reads + `git grep`, reporting both warm speedup and speedup including the one-time LSP cold start, plus total context token reduction.
  - Published verified `fastlsp 0.4.0` whole-task results on `fastapi` (88.70s → 1.41s warm, **63.1x** / **23.4x incl. cold start**, **97.6%** fewer tokens) and `zod` (107.44s → 3.33s warm, **32.3x** / **26.1x incl. cold start**, **90.7%** fewer tokens).
- **Repository Security & Issue Templates**:
  - Expanded root `SECURITY.md` with supported versions, private GitHub Security Advisories workflow, and threat-model summary.
  - Added structured `.github/ISSUE_TEMPLATE/bug_report.yml` and `.github/ISSUE_TEMPLATE/language_support.yml`.
- **Upgraded Real-Execution Benchmark Demo**:
  - Replaced `assets/demo-bench.gif` with a high-contrast studio-framed real execution recording featuring live running stopwatches across `check`, `outline`, and `impact` vs. `pyright`.

## [0.3.0] - 2026-12-24

### Added

- **Native App-Window Mode for `fastlsp ui`**:
  - Launches the local dashboard in frameless app-window mode (`--app=http://127.0.0.1:<port>`) using installed Edge, Chrome, or Chromium, with automatic fallback to the OS default browser.
  - Added `fastlsp ui --browser` to force opening in a normal browser tab.
  - Embedded `CARGO_PKG_VERSION` directly into the initial dashboard footer alongside live `/api/status` version updates.
- **Previewable & Reversible `fastlsp install`**:
  - `fastlsp install --dry-run` now auto-detects installed MCP client configs when `--client` is omitted, prints a readable unified diff preview of every planned file change, previews Windows Start Menu shortcut creation, and guarantees zero filesystem side effects.
  - Creates reversible `<path>.fastlsp.bak` backups before writing to any existing config file while preserving all pre-existing MCP server entries and unrelated keys.
  - On Windows, creates a Start Menu shortcut (`%APPDATA%\Microsoft\Windows\Start Menu\Programs\fastlsp.lnk`) pointing to the active `fastlsp.exe`, with `--no-shortcut` to opt out and clean removal on `--uninstall`.
- **One-Line Release Installers**:
  - Added root `install.sh` (macOS & Linux, x86_64 & arm64) and `install.ps1` (Windows x64 & ARM64) fetching GitHub Releases with strict `SHA256SUMS.txt` verification and PATH guidance/registration.
- **Reproducible Benchmark Scripts**:
  - Added `bench/reproduce.sh` and `bench/reproduce.ps1` supporting both local workspace benchmarking (`fastlsp bench`) and `--standard` corpus runs against pinned `fastapi`, `zod`, and `ripgrep` commits.

### Security & Reliability

- **Strict Workspace Path Confinement**:
  - Enforced canonical workspace-root confinement across `check`, `impact`, `context`, `outline`, and daemon RPC handlers, rejecting path-traversal escapes (`../../...`), symlinks resolving outside the workspace, and out-of-workspace absolute paths.
- **Child LSP Lifecycle Guardrails**:
  - Added configurable idle timeout via `FASTLSP_IDLE_TIMEOUT_SECS` (default 900s, safely clamped between 30s and 86,400s).
  - Hardened child language server teardown with bounded LSP `shutdown`/`exit` waits, dedicated Unix process groups (`SIGTERM` -> `SIGKILL`), Windows process-tree termination via Win32 ToolHelp snapshots + Job Objects, and `kill_on_drop(true)`.

## [0.2.1] - 2026-12-24

### Added

- **Cross-OS End-to-End Binary Smoke Tests**:
  - Added `tests/e2e_binary_smoke.rs` and wired it into the CI matrix across `ubuntu-24.04`, `macos-15`, `windows-latest`, and `windows-11-arm`, verifying `--version`, `doctor`, `stats --json`, a real MCP `stdio` JSON-RPC round-trip (`initialize` + `tools/list`), and `fastlsp ui --port 0 --no-open` HTTP `/api/stats` and `/api/status` health checks.

### Changed

- **Universal MCP Client Support & Client Alias Normalization**:
  - Unified legacy editor/agent client aliases across client detection, ledger normalization, and the local dashboard so overlapping signals map to a single canonical agent label.
  - Normalized and preserved any arbitrary MCP `clientInfo.name` or `FASTLSP_CLIENT` value verbatim (with clean alias normalization for known clients) instead of restricting to a hardcoded list.
  - Updated `README.md` and `docs/CONFIGURATION.md` to highlight universal `stdio` MCP compatibility with a clean `mcpServers` JSON snippet.

### Fixed

- **Monorepo Duplicate Workspace Rows**:
  - Fixed workspace resolution and baseline matching so sub-package calls inside a monorepo walk parent directories to match ancestor baselines and collapse into a single canonical workspace row with both call counts and measured `time_saved_ms`.
  - Preferred enclosing git repository roots in stats workspace labeling and unified prior sub-package entries automatically on ledger load and baseline recording.

## [0.2.0] - 2026-12-23

### Added

- **Local Savings Ledger (`fastlsp stats [--json] [--reset]`)**:
  - Zero-telemetry JSON ledger (schema v2) persisted atomically to the platform local data directory (`FASTLSP_STATS_PATH` override supported), tracking per-tool, per-language, per-workspace, and per-client invocations plus a 50-call rolling buffer.
  - Real measured savings accounting: token savings compare `outline` and `context` output bytes against the target file size on disk, and time savings compare `check` and `hook` durations against workspace CLI check baselines measured by `fastlsp bench`.
  - Automatic client attribution from MCP `clientInfo`, environment variables (`FASTLSP_CLIENT`), and parent-process inspection.
- **Embedded Local Dashboard (`fastlsp ui [--port <port>] [--no-open]`)**:
  - Zero-dependency loopback (`127.0.0.1`) HTTP dashboard displaying KPIs, breakdowns by agent, workspace, and tool, recent calls with positive tokens saved, live daemon/LSP RSS memory, shareable summary copy, and ledger reset.
  - On Windows, running `fastlsp` with no arguments from an interactive terminal opens the local dashboard.
  - Portable brand SVG/ICO assets and embedded Windows executable icon resource.

### Changed

- **`fastlsp bench` CLI Baseline Recording & Labeling**:
  - `fastlsp bench` now records workspace CLI check baselines whenever the checker process spawns and completes, including non-zero exit codes caused by real diagnostics (skipping recording only on spawn failure).
  - Replaced misleading `"Cold CLI"` output labels with `"CLI check"` to reflect that local build caches may already be warm.
- **Dashboard & Documentation**:
  - Aligned the dashboard "Recent calls" table to display `"Tokens saved"` consistently with the KPI card and breakdown tables.
  - Streamlined `README.md`, `docs/CONFIGURATION.md`, and `docs/SECURITY.md` with multi-language benchmark tables (Rust, Python, TypeScript).

### Security

- Hardened `fastlsp ui` against DNS rebinding via strict loopback `Host` header validation (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`) and against cross-site ledger resets via `Origin` and `Sec-Fetch-Site` validation on `POST /api/reset`.

## [0.1.0] - 2026-12-23

### Added

- **Persistent Polyglot LSP Daemon (`fastlsp daemon`)**:
  - Single-binary Rust architecture splitting a thin CLI/MCP shim from a persistent background daemon over length-prefixed JSON-RPC IPC.
  - Workspace pool keyed by `(manifest_root, language)` with nearest-manifest monorepo resolution, git worktree `.git` awareness, LRU eviction (default: 3 active workspaces), 15-minute idle TTL shutdown, and per-child RSS watchdog monitoring.
  - Automatic language server discovery for TypeScript/JavaScript (`vtsls`, `typescript-language-server`), Python (`basedpyright`, `pyright`), Rust (`rust-analyzer`), and Go (`gopls`), including project `.venv` and `node_modules/.bin` resolution.
  - Dedicated background `stderr` drain task on every language server child process to prevent anonymous pipe deadlocks.
  - Hybrid push (`publishDiagnostics`) + pull (LSP 3.17 `textDocument/diagnostic`) diagnostics engine with deterministic severity ordering and top-20 capping.
  - Disk/watcher document synchronization (`notify`) with UTF-16 column conversion and fuzzy identifier resolution.
- **IPC Security & Sandbox Isolation**:
  - Windows Named Pipe (`\\.\pipe\fastlsp-<user-hash>`) with user-SID-only DACL (`D:P(A;;GA;;;<USER_SID>)`) and Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) child process cleanup.
  - Unix domain socket inside a `0700` runtime directory with `0600` socket permissions and `flock`-serialized startup.
  - Binary protocol-version skew detection with automatic daemon restart.
  - Transparent in-process sandbox fallback when restricted environments deny local IPC socket creation.
  - Strict anti-RCE repository configuration policy blocking arbitrary executables or shell wrappers in repository `fastlsp.toml` files.
  - Hard 64 MB maximum frame cap on IPC and LSP JSON-RPC streams.
- **MCP Stdio Server (`fastlsp mcp`) & Compact Code-Intelligence Tools**:
  - Newline-delimited JSON-RPC 2.0 MCP server with sub-20ms `initialize` handshake (zero blocking on LSP warmup) and silent `stderr` (logs routed strictly to rotating files).
  - Clean empty-list handlers for `resources/list`, `resources/templates/list`, `prompts/list`, and `ping`.
  - Lean 4-tool MCP schema (`check`, `impact`, `context`, `outline`) fitting under 400 estimated tokens.
  - CLI equivalents for all tools (`fastlsp check`, `fastlsp impact`, `fastlsp context`, `fastlsp outline`, `fastlsp doctor`) with human-readable and `--json` output modes.
  - Zero-noise post-edit hook (`fastlsp hook --file <path>`) emitting 0 bytes to `stdout` when a file has no errors and a compact `[fastlsp]` error block when errors exist.
- **Configuration Installers & Benchmarks**:
  - `fastlsp install` with lossless TOML (`toml_edit`) and surgical JSON config updates, automatic `<file>.fastlsp.bak` backups, `--dry-run`, `--uninstall`, optional reversible rules injection (`--with-rules`), and `--print-config json|toml` for generic MCP hosts.
  - Local benchmark command (`fastlsp bench [--json]`) measuring cold CLI vs. warm `fastlsp check` latency, daemon/LSP RSS, and MCP schema footprint.
  - Reproducible stdlib-only public benchmark harness (`bench/run_bench.py`) and measured results report (`bench/RESULTS.md`).
- **Release & CI Infrastructure**:
  - Cross-platform CI (`ubuntu-24.04`, `windows-latest`, `windows-11-arm`, `macos-15`) running `rustfmt`, `clippy -D warnings`, full tests, and repository hygiene verification.
  - 6-target GitHub Release workflow with `SHA256SUMS.txt` checksums and GitHub build provenance attestations.
  - Official MCP Registry manifest (`server.json`).

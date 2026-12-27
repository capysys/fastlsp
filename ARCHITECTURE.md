# Architecture

fastlsp exists because language servers are accurate but slow to start. It keeps them running in a background daemon and gives short-lived callers, such as shells and coding agents, a small interface to them. It has no parser, type checker or index of its own: every diagnostic, reference and signature comes from a language server, or from Cargo for diagnostics of Rust.

This document describes the code as it is. For user-facing behavior see [docs/CONFIGURATION.md](docs/CONFIGURATION.md), and for the threat model [docs/SECURITY.md](docs/SECURITY.md).

## Overview

```text
 shell            MCP client                         browser
   │                  │ JSON-RPC lines over stdio       │ HTTP, 127.0.0.1 only
   ▼                  ▼                                 ▼
┌───────────┐   ┌──────────────┐                 ┌─────────────┐
│ CLI       │   │ fastlsp mcp  │                 │ fastlsp ui  │
│ cli.rs    │   │ mcp/stdio.rs │                 │ ui/mod.rs   │
└─────┬─────┘   └──────┬───────┘                 └──┬───────┬──┘
      └───── tools/ ───┘                            │       │ reads
               │ daemon/client.rs                   │       ▼
               │                             status │    stats ledger (JSON file),
               ▼                                    ▼    written by the CLI and MCP
   ┌──── ipc/: Unix socket or Windows named pipe ─────┐
   │  4-byte length + JSON, starts with a handshake   │
   └────────────────────────┬─────────────────────────┘
                            ▼
   ┌──────────── daemon, one per user ────────────────┐
   │ server/connection.rs → server/handlers.rs        │
   │ server/documents.rs    confine and sync the file │
   │ server/pool.rs         up to 6 warm sessions     │
   │ server/compile.rs      runs cargo check          │
   └──────┬───────────────────┬───────────────────┬───┘
          │ LSP over stdio    │                   │      lsp/client.rs
          ▼                   ▼                   ▼
    rust-analyzer           vtsls              pyright
```

All boxes labeled `fastlsp`, the CLI and the daemon are the same executable with different arguments.

## Path of a request

`fastlsp impact src/a.ts foo` runs through these steps:

1. `src/tools/impact.rs` resolves the path and rejects it if it leaves the workspace.
2. `src/daemon/client.rs` connects to the daemon, starts it if necessary and sends `lsp/impact` with the client's `PATH` and toolchain variables.
3. `src/daemon/server/documents.rs` confines the path again, to the workspace that every request has to name, finds the project and gets a session from the pool. It then forwards file changes and brings the document up to date with the disk.
4. `src/daemon/server/handlers.rs` locates the symbol and requests its references, repeating this if the project was still loading.
5. `src/tools/impact.rs` ranks, filters and shortens the result, and formats it as text.
6. `src/cli.rs` prints the text, or the result as JSON with `--json`. For MCP calls, `src/mcp/stdio.rs` wraps the text in a JSON-RPC response.
7. The calling process records the call in the local statistics.

The daemon returns data. Everything about presentation, such as ranking, limits and text, is up to the calling process.

## Daemon lifecycle

**Start.** There is no service to install. If a tool cannot connect, `start_daemon` in `src/daemon/client.rs` takes a per-user startup lock (`flock` on Unix, a named mutex on Windows), checks again, and starts `fastlsp daemon --foreground` detached. It then waits up to 15 seconds for the daemon to answer, and starts it again every two seconds, because a daemon that is still shutting down keeps the channel to itself. A daemon that accepts a connection but does not complete the handshake within ten seconds is reported as an error and not replaced.

**Versions.** Every connection starts with a handshake (`evaluate_handshake` in `src/ipc/mod.rs`):

| Client | Daemon's reaction |
| --- | --- |
| Newer than the daemon | Shuts down, and the client starts its own version |
| Same version, or older with the same `PROTOCOL_VERSION` | Serves it |
| Older with another protocol | Rejects it and keeps running |

An old binary somewhere on `PATH` can therefore never replace a newer daemon.

**Watchdog.** Every five seconds, `src/daemon/server/lifecycle.rs`

- shuts down sessions that were idle for 15 minutes (`FASTLSP_IDLE_TIMEOUT_SECS`),
- removes sessions whose server has exited,
- stops servers that use more than 2 GiB of memory together with their child processes, once no request uses them,
- stops servers while all of them together use more than three quarters of the physical memory (`FASTLSP_MAX_MEMORY_MB`): first unused ones, starting with the least recently used, and then those with requests, starting with the largest,
- stops the least recently used sessions above the limit that were in use before, and
- stops the daemon itself once it is idle for the same time and has no sessions left.

**Process trees.** The process fastlsp starts is often only a launcher: `pyright-langserver.exe` from pip starts Python, which starts Node.js. `src/ipc/processes.rs` therefore treats each server as a tree that is measured and ended as a whole, and independently of the other servers. On Windows, the tree is a job object of its own, which the process joins before it runs its first instruction. On Unix, it is a process group. A task in `src/lsp/client.rs` owns the process and ends the rest of the tree when it exits. Unix processes get `SIGTERM` first, and `SIGKILL` if any of the group is left after 300 ms.

**End.** On `fastlsp stop`, Ctrl-C, or `SIGTERM` and `SIGHUP` on Unix, the daemon shuts down its servers and gives open connections one second to deliver their last responses. Requests in progress fail before their server is told to stop, because servers reject what they have not finished, which looks like an answer. They get an error code of their own (`DAEMON_STOPPING_CODE`), and clients send them again to the next daemon. If it is killed instead, the job objects end the servers on Windows and `PR_SET_PDEATHSIG` on Linux. macOS has no equivalent, so servers there depend on noticing that their input was closed.

**Fallback.** If a sandbox denies access to the channel, the request runs on a daemon state inside the calling process. One CLI command then pays for a cold start every time, while `fastlsp mcp` keeps that state for as long as it runs.

## IPC

| | Linux, macOS | Windows |
| --- | --- | --- |
| Module | `src/ipc/unix.rs` | `src/ipc/windows.rs` |
| Channel | Unix domain socket `fastlsp.sock` in `$XDG_RUNTIME_DIR/fastlsp` or `~/.cache/fastlsp` | Named pipe `\\.\pipe\fastlsp-<user-hash>` |
| Access | Socket `0600`, directory `0700` | Access list with only the user's SID, remote clients rejected |

A frame is a 4-byte big-endian length followed by JSON, at most 64 MiB. The methods are `lsp/check`, `lsp/impact`, `lsp/context`, `lsp/outline`, `daemon/status`, `daemon/shutdown`, `daemon/ping` and `daemon/cancel`.

A client uses one connection for all of its requests, including concurrent ones. The CLI opens it for a command, and the MCP server keeps it until the daemon is replaced. The daemon works on up to 32 requests of a connection at a time and holds up to 1,024. Responses are sent as they finish and matched by `id`.

**Cancellation.** If a caller gives up, the client sends `daemon/cancel` with the `id` of the request. The daemon only looks for it among the requests of the same connection. When a connection ends, all of its requests are cancelled. Either way, the language server receives `$/cancelRequest` for what it is still working on. Two things go on: a start of a language server, which the next request takes over, and bringing documents up to date, because a message that was only half accounted for would leave the server with another text than fastlsp thinks.

**Deadlines.** The daemon answers every request within 120 seconds (`FASTLSP_REQUEST_TIMEOUT_SECS`), if need be with an error. The client asks every 30 seconds with `daemon/ping` whether the daemon is still working, and gives up if there is no answer within ten. This does not count as one of the 32 requests, or else a busy daemon would look like a dead one.

## Sessions and server discovery

A session is one running language server. Its key (`SessionKey` in `src/daemon/server/session.rs`) consists of the nearest project manifest, the git worktree, the language, with TypeScript and JavaScript sharing one, and the toolchain of the client. The packages of a monorepo and the worktrees of a repository get separate servers.

The toolchain is a hash (`toolchain_id` in `src/daemon/registry.rs`) of the language servers and programs such as `python`, `node` and `cargo` that the `PATH` of the client leads to, and of the variables that decide what a server reports, such as `VIRTUAL_ENV` and `RUSTFLAGS`. Clients before 0.8.0 do not send their variables and get those of the daemon, so they never share a server with newer ones. Two clients that only differ in other ways share a server. It is computed again after a minute.

A linked worktree may be inside of the main checkout. Its files belong to its own sessions only: the watcher, checks of a directory and the stored diagnostics of the main checkout leave them out.

`src/daemon/server/pool.rs` keeps at most six sessions (`FASTLSP_MAX_SERVERS`) and evicts the least recently used one. Every request holds a lease on its session, and a session with leases is never evicted, so there can be more than six for a while. Concurrent requests for the same new workspace share one start, and a slow start does not hold up other workspaces. A session is replaced when its server exits, the git branch or a `tsconfig.json` changes, or it is not known which files changed. A request that fails because the server died is repeated once on a new session, unless it was stopped for its use of memory.

**Hung servers.** After a request that timed out or was abandoned, and after a check that is not complete, `src/lsp/client.rs` sends the server a request that it has to reject. If the server says nothing at all until five seconds after it was asked, it is ended, and requests that came later are repeated on a new one. Two things give it more time, namely half of the time that a request may take, which is 60 seconds by default:

- An older request still waits for it. A client that gives up early must not end what others wait for.
- It replaces a server that was hung, and has not answered anything yet. Pyright says nothing while it analyzes a large file, and would otherwise be replaced over and over.

A server that leaves a message unread for the longer time is ended even if it is not silent. Messages to a server are written by a task of their own, so an abandoned request never leaves half a message behind.

**Watched files.** `src/daemon/sync.rs` collects the changes of a workspace until the next request passes them on. When a directory is moved away, no platform says what was in it, so `src/daemon/listing.rs` keeps the names of all files, and each one is reported as deleted. If a path is gone that was never listed, or changes were lost, the session is replaced. On Linux, a new directory is only watched once it has been reported. It is listed after that, and if it is gone by then, nobody knows what was in it and the session is replaced as well.

`resolve_server` in `src/daemon/registry.rs` chooses the server. Configuration is optional and comes first:

1. A `fastlsp.toml` next to the project manifest names a built-in server or an allowlisted binary. If that server is not installed, the request fails.
2. `[presets]` in the user's global `config.toml` names a preferred built-in server. If it is not installed, the search continues.
3. Otherwise, the first built-in server found is used, in the order of the table below. Any server installed in a trusted project wins over all others.

Built-in servers are looked for in these places:

1. The project's own tools: `.venv`, `venv` and `.conda` for Python, `node_modules/.bin` for TypeScript, JavaScript and Python, up to the root of the git repository. Only directories that the user lists in `trusted_workspaces` count (`src/daemon/trust.rs`).
2. The `PATH` of the client that sent the request.
3. The `PATH` the daemon was started with.

| Language | Built-in servers, in order of preference |
| --- | --- |
| TypeScript, JavaScript | `vtsls`, `typescript-language-server` |
| Python | `basedpyright`, `pyright` |
| Rust | `rust-analyzer` |
| Go | `gopls` |

Servers in `PATH` can run programs of the project as well: TypeScript servers load its compiler and BasedPyright starts the interpreter of its virtual environment. In an untrusted project, `src/lsp/untrusted.rs` turns this off with `initializationOptions` and finds out whether that changes the result, which is then `partial`.

The daemon and the servers do not inherit the environment. `src/environment.rs` picks the variables that are passed on.

## Knowing when an answer is complete

Most servers answer while they are still loading, from whatever they know by then, and the answer looks complete. Every result of `check` therefore has a status, defined in `src/lsp/verdict.rs`: `complete`, `partial`, `stale` or `unavailable`. An unknown status counts as `partial`, and only `complete` may be shown as clean. Three modules decide which one it is.

**`src/lsp/readiness.rs`** tracks whether the project has been loaded. Each server announces it differently: `rust-analyzer` with its `quiescent` status, Pyright and BasedPyright with a log message about the source files found, TypeScript servers with the end of a progress report. Requests wait for that signal, by default up to 30 seconds for Rust, 20 for Go and 15 for the others (`FASTLSP_INDEXING_TIMEOUT_SECS`). After that, the partial answer is returned and marked as `indexing`.

**`src/lsp/settle.rs`** decides how long `check` waits for diagnostics. Servers push them, return them on request, or both, and `src/lsp/diagnostics.rs` merges the two. What was pushed before the latest edit is not taken for its result. A warm server gets up to two seconds to report on an edited file. TypeScript servers that only push can never be `complete`, because they report in parts without saying which one is the last. A broken `tsconfig.json` or Pyright configuration, which the servers replace by defaults without a word, makes the result `partial`.

**`src/daemon/server/compile.rs`** answers `check` for Rust with a run of `cargo check` that belongs to the daemon, without a language server. `rust-analyzer` lacks most compiler errors, such as those of the borrow checker, and only passes on some of what the compiler says. `src/daemon/cargo.rs` starts the run for the package of the file, or for the whole workspace if a directory is checked: all targets, the default features, and with `--keep-going`, so that the first error does not hide others. A result for a file names the package in its scope. Four things decide whether it is `complete`:

- **What the compiler says.** Errors with a location become diagnostics. Without one, as from the linker, the result is `partial`. It also is if Cargo names any other reason for its failure than crates with errors, such as a build script or a compiler that crashed. If Cargo cannot start to check, as with a broken manifest, it is `unavailable`.
- **What the compiler has read.** The dependency information next to each compiled crate lists its source files. A file that is in none of them belongs to no crate, or is left out by a `cfg`, and is `partial`. For a directory, the client names its files, and one that is in no compiled crate and has no error itself is enough.
- **Errors in other files** of the package or its dependencies. They are counted, and make the result for a file without errors `partial`, because the compiler may have stopped before it got there.
- **Edits during the run.** If one of these files was modified after the start of the run, its content decides whether the check starts over, up to three times and not beyond the limit for loading a project. After that, the result is `stale`.

A request only uses a run that began after it. Concurrent requests for the same package and toolchain wait for each other instead of making Cargo queue up their runs, and share the next one. A run that takes longer than a request may wait goes on, because the crates it has compiled make the next one faster. It ends after ten minutes, or with the daemon.

Pyright and BasedPyright need more care. They analyze in slices, and after each one they publish diagnostics for every changed file. For files whose turn has not come yet, these are the old diagnostics under the new version. Only then do they announce by progress that they are not done. After such a report, `check` sends a request that no server knows. The error in return proves that an announcement would have arrived by now. If there is one, `check` waits for the end of the analysis.

Files are always read from disk. `src/daemon/sync.rs` compares the content of the requested file and of all other open documents with what the server has, because an edit can keep the size and the modification time. A file watcher reports changes of files that are not open. If the operating system drops some of them, or a directory disappears without its files being named, the server is replaced, because nobody knows what it missed. On Windows, `DirectoryWatcher` in `src/ipc/windows.rs` does this, because version 7 of the `notify` crate ignores dropped changes there. `tsserver` does not listen to these reports and has its own watchers, which on macOS ignore a change that keeps the modification time, so it is asked to read changed files again. For configuration files, it only has those watchers. It may cache an unfinished version of a file that `tsconfig.json` extends for as long as it runs, so an edited `tsconfig.json` or `jsconfig.json` restarts it. After an edit of another JSON file, `check` waits until half a second has passed, because `tsserver` gives no sign of having noticed. LSP can only transfer text, so a file that is not UTF-8 or contains a NUL byte is an error, and `check` on a directory skips it and is `partial`. If files change during a check, it starts over, up to three times and not beyond the limit for loading a project. After that, the result is `stale`. At most 128 documents stay open per server.

## Symbol lookup and impact

LSP requests take a position, but callers know names. `resolve_symbol` in `src/lsp/fuzzy.rs` finds the position in this order:

1. An occurrence in the line given by the caller.
2. A symbol the server reports for the document with exactly this name, the outermost one first.
3. A symbol whose qualified name ends with it, such as `(*Router).Match`.
4. Another occurrence in the code, declarations first. `src/lsp/masking.rs` hides comments and strings.
5. A symbol of the server that only differs in case.

"Fuzzy" means tolerant of case and qualification. There is no matching by edit distance, so a misspelled name is an error.

`impact` then requests all references to this position. The result is a flat list and **not a call graph**: it contains direct references, and callers of callers take another call. `src/tools/impact.rs` puts production code before documentation, tests, examples and third-party code (`src/tools/path_filter.rs`), counts references per file and prints up to 30 of them. `src/tools/tsconfig.rs` adds a note if TypeScript projects next to the current one may hold further references.

## MCP server

`src/mcp/stdio.rs` handles newline-delimited JSON-RPC 2.0 without an MCP library. It offers four tools and no resources or prompts.

- `initialize` is answered without contacting the daemon, so clients start quickly.
- Tool calls run concurrently, up to 16 at a time, and are answered as they finish. Everything else, such as `ping`, is answered at once. Only the loop writes to standard output, one complete line at a time.
- `notifications/cancelled` stops a tool call. When the client closes the input, calls in progress get up to two minutes to finish.
- A line that is not valid UTF-8 or JSON is answered with error `-32700`, and arguments of the wrong type with `-32602`. Neither ends the server.
- Tool results are the same text as on the command line, not JSON, to save tokens.
- The `tools/list` result has 1,475 characters, which is about 369 tokens at four characters per token. Tests enforce a limit of 1,600 characters.
- Nothing is written to standard error, because some clients never read it and the pipe would fill up.

## Local dashboard

`fastlsp ui` serves one HTML page, `src/ui/dashboard.html`, that is compiled into the binary. It is a separate foreground process and not part of the daemon. A minimal HTTP/1.1 server in `src/ui/mod.rs` binds to `127.0.0.1` and has these routes: `GET /`, `GET /api/stats`, `GET /api/status` and `POST /api/reset`. It checks the `Host` header and rejects cross-site resets.

The numbers come from a ledger in the user's data directory. `src/stats/storage.rs` appends each call to a journal and merges it into the ledger from time to time, so recording does not slow down a call.

## Limits of the design

- Accuracy, language support and memory use are those of the language server.
- The first call in a project is as slow as the server's own start.
- Memory is measured every five seconds. A server that grows faster than that can exceed the limits for a moment.
- A client whose toolchain or variables differ from those of others needs a language server of its own for the same project.
- The daemon serves a single user. There is no remote mode.
- All tools are read-only.

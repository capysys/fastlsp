# Configuration

fastlsp works without a configuration file. Run `fastlsp doctor` to see which language servers it found and which paths it uses.

## MCP clients

fastlsp works with **any MCP-compatible coding agent or editor** over standard `stdio` MCP — including Grok Build, Claude Code, Codex, or any custom MCP client.

### Universal `stdio` setup

Add `fastlsp mcp` to your client's MCP server configuration:

```json
{
  "mcpServers": {
    "fastlsp": {
      "command": "fastlsp",
      "args": ["mcp"]
    }
  }
}
```

For TOML-based clients (`fastlsp install --print-config toml`):

```toml
[mcp_servers.fastlsp]
command = "fastlsp"
args = ["mcp"]
```

You can also print the JSON snippet with `fastlsp install --print-config json`. If the client does not inherit your `PATH`, use the absolute path of the binary as `command`.

### Automatic setup

For supported local config layouts, `fastlsp install` edits the client's configuration file in place and preserves all unrelated keys, their order and comments. Before each change, it saves a backup next to the file as `<file>.fastlsp.bak`, or `.fastlsp.bak.1` and so on, because existing backups are never overwritten.

```bash
# Show the planned changes without writing anything
fastlsp install --client claude --with-rules --dry-run

# Apply them
fastlsp install --client claude --with-rules

# Remove the server entry and the rules block
fastlsp install --client claude --uninstall --with-rules
```

| `--client` | MCP configuration | Rules file (`--with-rules`) |
| --- | --- | --- |
| `claude` | `~/.claude.json` | `~/.claude/CLAUDE.md` |
| `codex` | `~/.codex/config.toml` | `~/.codex/AGENTS.md` |
| `antigravity` | `~/.gemini/config/mcp_config.json` | `~/.gemini/GEMINI.md` |
| `all` | All of the above | All of the above |

`--uninstall` brings back the original bytes from the latest backup if nothing else in the file has changed since. Otherwise it only removes what fastlsp has added and keeps your changes, after another backup. A file is only deleted if `install` has created it, which it records in `<file>.fastlsp.created`, and if it still has the same content.

`--with-rules` adds a short block, between `<!-- fastlsp:start -->` and `<!-- fastlsp:end -->`, that tells the agent when to use each tool.

## Post-edit hook

```bash
fastlsp hook --file src/lib.rs
```

The hook always prints one line with its status, followed by the errors of the file:

```text
[fastlsp] complete: no errors in src/lib.rs (only this file, compiled with package shop)
[fastlsp] complete: 1 error in src/lib.rs (only this file, compiled with package shop)
  L6:5 expected String, found u32
[fastlsp] partial: no verdict on src/app.ts (only this file): no answer within 40 s, run 'fastlsp check' on it later
[fastlsp] unavailable: notes.txt was not checked: unsupported language for path: notes.txt
```

It exits with 0 for `complete`, even if there are errors, with 3 for `partial` and `stale`, and with 1 for `unavailable`. That includes files in unsupported languages, so limit the hook to source files if your client treats code 1 as a failure. Up to 0.7.1, the hook printed nothing and exited with 0 in all of these cases except errors.

After 40 seconds without an answer, the hook says that there is no verdict and exits with 3. `--max-wait <SECONDS>` (1 to 600) changes that, for example if your client gives up earlier.

## Language servers

| Language | Servers, in order of preference | Workspace root |
| --- | --- | --- |
| TypeScript, JavaScript | `vtsls`, `typescript-language-server` | `tsconfig.json`, `jsconfig.json`, `package.json` |
| Python | `basedpyright`, `pyright` | `pyproject.toml`, `pyrightconfig.json` |
| Rust | `rust-analyzer`, and `cargo` for `check` | `Cargo.toml` |
| Go | `gopls` | `go.mod` |

fastlsp looks for a server in this order:

1. In a [trusted workspace](#trusted-workspaces): `.venv`, `venv` or `.conda` (Python) and `node_modules/.bin` (Python, TypeScript, JavaScript) in the project, then in its parent directories up to the root of the git repository. Outside of git, only in the project itself.
2. The `PATH` of the CLI command or MCP server that sends the request.
3. The `PATH` the daemon was started with.

A server in a trusted project is used even if a preferred one is on `PATH`, unless your configuration names a preset. `fastlsp doctor` shows which program runs for each language in the current directory and where it was found, and which servers of an untrusted project are left alone. It also names the `fastlsp` on your `PATH` and the binary of the running daemon if they are not the one you called.

Each workspace is identified by its nearest manifest and its language, so packages in a monorepo get their own server, and so do the worktrees of a repository. A worktree inside of the main checkout, for example in `worktrees/feature`, is not part of a check of the main checkout. TypeScript and JavaScript share one. The search for a manifest stops at the root of the git repository. A server is restarted when the git branch changes or its process exits, and a TypeScript server also when a `tsconfig.json` or `jsconfig.json` changes.

### Global configuration

Location: `%APPDATA%\fastlsp\config.toml` on Windows, `$XDG_CONFIG_HOME/fastlsp/config.toml` or `~/.config/fastlsp/config.toml` elsewhere. `fastlsp doctor` prints it. If none of these variables holds an absolute path, there is no global configuration.

```toml
# Preferred server per language: typescript, python, rust or go.
# "typescript" also covers JavaScript.
[presets]
python = "pyright"

[security]
# Directories whose own tools may run.
trusted_workspaces = ["/home/me/work", "/home/me/oss/fastlsp"]
# Further environment variables for language servers.
pass_env = ["DATABASE_URL"]
# Absolute paths that a repository configuration is allowed to select.
allowlisted_binaries = ["/opt/custom/lsp-server"]
```

Run `fastlsp stop` after changing the file, so that language servers start again with the new settings.

### Trusted workspaces

Programs that come with a project, such as `node_modules/.bin/vtsls` or `.venv/bin/basedpyright`, can do anything your account can. fastlsp only runs them, and lets language servers use the TypeScript version and Python environment of the project, if the project is in `trusted_workspaces`. An entry is an absolute path and covers everything below it. If it is only a package of a repository, tools of the rest of the repository stay unused. On Windows, write it in single quotes: `'C:\Users\me\work'`.

Without that, fastlsp uses the servers on your `PATH`. The result of `check` is `partial` if it would differ, and says why:

- The project has a Python environment. Its packages were not used, so an import of one of them looks like an error.
- The project has another version of TypeScript than the server.

If the only server is one of the project, the error names it.

### Environment variables

Language servers get the variables they are known to need, such as `PATH`, `HOME`, proxies without a password, and those of Cargo, Go, Node.js, Python and C compilers. Everything else is left out, above all names that contain `TOKEN`, `SECRET`, `PASSW`, `KEY`, `AUTH` or `SSH`. Paths in a workspace that is not trusted are removed from most of the others. If a build script or a private registry needs one of them, list its name in `pass_env`. `src/environment.rs` has the whole list.

Variables about toolchains, such as `VIRTUAL_ENV`, `PYTHONPATH`, `RUSTFLAGS` and `GOOS`, and those in `pass_env` come from the process that calls fastlsp. If they differ between two shells, or if their `PATH` leads to another `python`, `node`, `cargo` or language server, each gets a language server of its own for the same project.

All others, such as `HOME`, proxies and `FASTLSP_*`, are those the daemon was started with. To change one, run `fastlsp stop`, and the next call starts a new daemon.

### Repository configuration

A `fastlsp.toml` next to the project manifest can select a built-in server:

```toml
[servers.python]
preset = "basedpyright"
```

It can also set `binary` to an absolute path, but only one listed in your global `allowlisted_binaries`. Anything else is rejected. A binary named like a built-in server is started with that server's default arguments. [SECURITY.md](SECURITY.md#repository-configuration) explains why.

## References

`fastlsp impact <file> <symbol>` prints the number of references in each file, followed by the references themselves. Production code comes first. Files in directories such as `docs`, `docs_src`, `tests`, `examples`, `benches`, `fixtures`, `vendor` and `node_modules`, test files next to the code, and files outside the workspace follow.

| CLI option | MCP argument | Meaning |
| --- | --- | --- |
| `--summary-only` | `summary_only` | Only the number of references per file |
| `--path-filter <pattern>` | `path_filter` | Keep only matching files |
| `--exclude <pattern>` | `exclude` | Leave out matching files |
| `--limit <n>` | `limit` | Reference lines to print, 30 by default and at most 500 |
| `--offset <n>` | `offset` | Reference lines to skip |
| `--line <n>` | `line_hint` | Line of the symbol, if its name occurs more than once |

Several patterns are separated by commas. The CLI options can also be repeated, and the MCP arguments accept arrays. Patterns ignore case and apply to paths within the workspace:

- `docs_src` matches every path that contains it.
- `fastapi/` or `src/router` matches paths that start with it, or that contain it at the start of a directory or file name.
- `*.py`, `src/**/*.ts` or `docs*/` is a glob. `*` stays within one directory and `**` does not. A matching directory includes everything in it.

```bash
fastlsp impact fastapi/encoders.py jsonable_encoder --exclude docs_src,tests
```

Without `--line`, fastlsp picks the outermost declaration with that name in the file, or else its first use in the code. Names in comments and strings are ignored.

TypeScript servers load the nearest `tsconfig.json`. If it has an empty `files` list or project references, and there are other `tsconfig.*.json` files next to it, a note at the end names those files, because references in their projects may be missing.

## Daemon

The daemon starts on the first call. You can also control it directly:

```bash
fastlsp status           # or: fastlsp daemon --status
fastlsp stop             # or: fastlsp daemon --stop
```

`fastlsp status` lists the warm language servers with the memory they use, including their child processes.

`fastlsp check` waits up to 2 seconds for the server to report on an edited file, and longer if Pyright or BasedPyright announces that it is still analyzing. For Rust, the daemon runs `cargo check --all-targets` for the package of the file, up to the limit for loading a project, and no language server is needed. The scope names the package, such as `file src/lib.rs only, compiled with package shop`: packages that use it are not checked. If the run takes longer, the result is `partial`, and the run goes on so that the next call is faster.

For a directory, it checks every source file, for at most 45 seconds. A result that ran out of time is `partial`. Rust files are checked together, one compiler run per Cargo workspace, and the result is only `complete` if each of them belongs to a crate that compiled or has an error itself. If files are left out, because they are not UTF-8 text, are larger than 16 MiB or are links that leave the workspace, the result is `partial` and says why. Checking such a file by itself is an error.

### Status of a check

Every result of `check` ends with its status and scope, such as `[status: partial | scope: 41 of 43 files in src | skipped 2 non-UTF-8/binary files]`. With `--json`, they are in `status`, `reason` and `scope`.

| Status | Meaning | Exit code |
| --- | --- | ---: |
| `complete` | The whole scope was checked in its current state. Without errors, it is clean. | 0 |
| `partial` | Some of the scope was not checked, or not to the end | 3 |
| `stale` | The result may describe an earlier state of the files | 3 |
| `unavailable` | Nothing was checked | 1 |

Other reasons for `partial`:

- The configuration is broken, for example `tsconfig.json` extends a file that does not exist. The language servers fall back to defaults that hide errors.
- A Rust file has no errors, but other files of its package or a dependency do. The compiler may have stopped before it got to the file.
- No crate of the package contains a Rust file, or a `cfg` leaves it out on this platform.
- The project has a TypeScript version or a Python environment of its own that was not used, because it is not a [trusted workspace](#trusted-workspaces).
- The Rust compiler crashes or reports an error without a location, or a build script fails, even if there are other errors.
- The language server only reports in parts, like TypeScript servers without `tsserver` requests.

### Loading a project

A language server that was just started knows only part of the project, so the first requests wait until it has loaded everything they depend on: up to 30 seconds for Rust, 20 for Go and 15 for TypeScript, JavaScript and Python. Set `FASTLSP_INDEXING_TIMEOUT_SECS` (1 to 600) in the environment of the process that starts the daemon to change the limit for all languages. Requests to a loaded server do not wait.

If the limit passes, the result of `check` is `partial`. `impact`, `context` and `outline` return what the server knows so far, followed by:

```text
[warning: language server still indexing — results may be incomplete; retry in a moment]
```

With `--json`, the result contains `"indexing": true` and the warning goes to standard error.

| Exit code | Meaning |
| --- | --- |
| 0 | Complete result, even if it is empty or lists errors |
| 1 | Error, or a check that is `unavailable` |
| 2 | Invalid arguments |
| 3 | Incomplete result: a `partial` or `stale` check, or a server that is still indexing |

On Linux and macOS, the daemon runs in its own session and shuts down cleanly on `SIGTERM`, `SIGINT` and `SIGHUP`.

These limits apply:

| Limit | Value |
| --- | --- |
| Warm language servers | 6, least recently used is evicted (`FASTLSP_MAX_SERVERS`) |
| Open documents per language server | 128, least recently used is closed |
| Size of a file | 16 MiB, larger ones are not read |
| Diagnostics for files outside the workspace | 64 files |
| Reference lines per `impact` call | 500 |
| Symbols listed by `outline` | 200, innermost are omitted first |
| Idle shutdown | 15 minutes (`FASTLSP_IDLE_TIMEOUT_SECS`) |
| Memory per language server | 2 GiB including its child processes, then the server is stopped once it is unused |
| Memory of all language servers | Three quarters of the physical memory (`FASTLSP_MAX_MEMORY_MB`, at least 256) |
| Time per request | 120 seconds (`FASTLSP_REQUEST_TIMEOUT_SECS`, 1 to 3600) |
| Silence of a language server | 5 seconds if everyone who waited for it has given up, otherwise half of the time per request, then it counts as hung and is replaced |

Each package of a monorepo takes one language server per language. If you work on more than six at a time, set `FASTLSP_MAX_SERVERS` (1 to 64) in the environment of the process that starts the daemon, for example the MCP client, and run `fastlsp stop` once.

If all language servers together exceed their memory limit, unused ones are stopped first, starting with the least recently used. If that is not enough, the largest one in use is stopped as well. Its requests fail with an error that names the limit. No other limit stops a server while it works on a request, unless it is hung.

A request that takes too long fails with an error that contains `timed out`. If the language server is the reason, it is replaced once it has been silent for five seconds. If the new one hangs as well, it gets half of the time per request, because it may just be slow. `FASTLSP_REQUEST_TIMEOUT_SECS` applies to the process that has it in its environment. The daemon uses the value it was started with for others, and to tell when a server is hung. If you raise `FASTLSP_INDEXING_TIMEOUT_SECS` above 30 seconds, requests by default get 90 seconds more than that.

## Updates

`fastlsp update` downloads the latest GitHub release for your platform, verifies it against `SHA256SUMS.txt`, stops the daemon and replaces the binary. It needs `curl` and `tar`, which Windows, macOS and most Linux distributions include. Restart connected MCP clients afterwards so they load the new version. Homebrew installs are left alone; use `brew upgrade capysys/tap/fastlsp`.

On Windows the previous binary stays as `fastlsp.exe.old` until the next time fastlsp starts.

`fastlsp doctor` and `fastlsp ui` check for a new release at most once every 24 hours and mention it if there is one. Set `FASTLSP_NO_UPDATE_CHECK=1` to disable this check. No other command looks for updates.

## Stats and dashboard

```bash
fastlsp stats                      # totals in the terminal
fastlsp stats --json               # the full ledger
fastlsp stats --reset              # delete all recorded calls and baselines
fastlsp ui --port 4747 --no-open   # port 0 picks a free port
```

The ledger keeps running totals and the last 50 calls. New calls are first appended to `stats.json.pending` next to it and merged into the ledger from time to time, so read the numbers with `fastlsp stats --json` instead of opening the file.

- **Client** comes from the `clientInfo.name` any MCP client sends on `initialize`, or from environment variables and parent processes. Known aliases normalize cleanly (for example Grok Build, Claude Code, and Codex), while any other MCP client name is preserved verbatim. Set `FASTLSP_CLIENT` to choose the label yourself.
- **Tokens saved** covers `outline` and `context` only. It is the size of the file minus the size of the output, divided by 4. A call that returns more than the file counts as zero.
- **Time saved** needs a baseline. `fastlsp bench` times the CLI checker once for the workspace: `cargo check`, `tsc --noEmit`, `pyright` or `go vet`. Each later `check` or `hook` call in that workspace is credited with that time minus its own duration; other tools are not counted toward time saved.

## Files

| | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Ledger | `%LOCALAPPDATA%\fastlsp\stats.json` | `~/Library/Application Support/fastlsp/stats.json` | `$XDG_DATA_HOME/fastlsp/stats.json` or `~/.local/share/fastlsp/stats.json` |
| Logs | `%LOCALAPPDATA%\fastlsp\logs` | `$XDG_CACHE_HOME/fastlsp/logs` or `~/.cache/fastlsp/logs` | Same as macOS |
| Update check | `%LOCALAPPDATA%\fastlsp\update-check.json` | `$XDG_CACHE_HOME/fastlsp/update-check.json` or `~/.cache/fastlsp/update-check.json` | Same as macOS |

`FASTLSP_STATS_PATH` overrides the ledger location.

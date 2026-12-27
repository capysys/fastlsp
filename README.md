<p>
  <a href="https://capysys.github.io/fastlsp/">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="site/logo-dark.svg">
      <img src="site/logo-light.svg" width="72" height="72" alt="fastlsp logo">
    </picture>
  </a>
</p>

# fastlsp

Keeps your language servers warm, so AI coding agents and editors get diagnostics, references and types without a cold start on every call.

One Rust binary: a background LSP daemon, an MCP server with four tools, and a CLI. It works with TypeScript, JavaScript, Python, Rust and Go through the language servers you already have installed.

<a href="https://capysys.github.io/fastlsp/"><img src="site/media/fastlsp-v070-readme.gif" width="100%" alt="Speed race on fastapi/fastapi: fastlsp check on the edited file finishes in 1.37 s, pyright on the whole package in 10.27 s"></a>

<sub><code>fastapi/fastapi</code>, same edit, same machine. <code>pyright</code> checks the whole package, fastlsp checks the edited file through a warm daemon. <a href="https://capysys.github.io/fastlsp/">Watch the clips with sound</a>.</sub>

## Install

```bash
cargo install fastlsp
```

`cargo install fastlsp` installs the crate published on [crates.io](https://crates.io/crates/fastlsp). Prebuilt binaries follow the latest [GitHub release](https://github.com/capysys/fastlsp/releases) and are verified with SHA-256:

```bash
# Homebrew (macOS, Linux)
brew install capysys/tap/fastlsp

# Install script (macOS, Linux)
curl -fsSL https://raw.githubusercontent.com/capysys/fastlsp/main/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/capysys/fastlsp/main/install.ps1 | iex
```

Then check which language servers it found:

```bash
fastlsp doctor
```

No configuration file is needed.

## Benchmarks

| Task | Baseline | fastlsp | Change | Measured with |
| --- | ---: | ---: | ---: | --- |
| Check after an edit, `fastapi/fastapi` | 10.27 s (whole package) | **1.37 s** (edited file) | **7.5× faster** | 0.6.0, Windows 11 |
| References to `match`, `honojs/hono` | 11,115 tokens | **169 tokens** | **-98.5%** | 0.7.0, `o200k_base` |
| Check after an edit, `honojs/hono` | 1.60 s (project without tests) | **140.6 ms** (edited file) | **11.4× faster** | 0.7.0, Windows 11 |
| Repeat TypeScript check, `colinhacks/zod` | 11.67 s (whole project) | **84.1 ms** (one file) | **138.8× faster** | 0.1.0, Linux |

- **Check:** `pyright fastapi` checks the whole package, `fastlsp check fastapi/applications.py` checks the edited file through a warm daemon. The difference is 8.90 s. Measured again with 0.7.0, the medians are 8.88 s and 1.69 s. On hono the baseline is `tsc --noEmit -p tsconfig.build.json`.
- **Rust:** `fastlsp check` runs `cargo check --all-targets` for the package of the file, so it is never faster than Cargo. After an edit in this repository, Cargo took 3.64 s and fastlsp 3.83 s (development version after 0.7.2, Windows 11). What you get for it is a short answer that says what it covers.
- **References:** `git grep -nw match -- src` against `fastlsp impact src/router.ts match --summary-only`, at commit `4e045df`. fastlsp returns 16 exact references across 12 files, with no `--line` needed.
- **Repeat check:** `tsc --noEmit` against `fastlsp check` on an unchanged file through a warm daemon.
- **MCP schema:** 1,475 characters for all four tools, about 369 tokens.
- **Daemon status:** 18.7 ms with 0.7.0 on Windows 11. This is `fastlsp daemon --status`, median of 31 runs with process start included. It measures the daemon answering, not a project check.
- **Binary:** 1,743,360 bytes on Windows x64 (~1.7 MB). The test suite has 275 passing tests.

Run `fastlsp bench` to measure your own project. [docs/BENCHMARKS.md](docs/BENCHMARKS.md) has the full 0.7.0 results, hardware and commands. Whole-task runs and older versions are in [bench/RESULTS.md](bench/RESULTS.md).

## MCP server

fastlsp works with any MCP client that supports stdio. Add it to the client's configuration:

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

`fastlsp install --print-config json` prints this snippet, and `toml` prints it for TOML clients. `fastlsp install --dry-run` previews automatic setup for supported clients, and `fastlsp install` applies it and keeps a `.fastlsp.bak` backup of each file it changes, from which `--uninstall` restores the original. See [docs/CONFIGURATION.md](docs/CONFIGURATION.md).

| Tool | Returns |
| --- | --- |
| `check` | Diagnostics for a file or directory, errors first, up to 20, and whether the result is complete |
| `impact` | References to a symbol, counted per file with production code first, then up to 30 call sites (more with `limit` and `offset`) |
| `context` | Type signature, documentation and definition of a symbol |
| `outline` | Symbols in a file with their line ranges |

## CLI

Each tool is also a command:

```bash
fastlsp check src/router.ts
fastlsp impact src/router.ts match --summary-only
fastlsp context src/router.ts match
fastlsp outline src/router.ts
```

| Command | Purpose |
| --- | --- |
| `fastlsp doctor` | Show which programs run and where they were found, and daemon health |
| `fastlsp status` | Show the running daemon, its language servers and their memory use |
| `fastlsp stop` | Stop the daemon |
| `fastlsp hook --file <path>` | Post-edit check, states its status and lists errors |
| `fastlsp bench` | Compare your own checker with a warm daemon |
| `fastlsp stats` | Time and token totals in the terminal |
| `fastlsp ui` | The same totals in a local dashboard (`127.0.0.1:4747`) |
| `fastlsp update` | Install the latest release, or only look for one with `--check` |

### What a result covers

Every answer of `check` and `hook` states its status and scope. Only `complete` without errors means clean, and only for the scope it names:

```text
No diagnostics.
[status: complete | scope: file src/router.ts only]
```

| Status | Meaning | Exit code |
| --- | --- | ---: |
| `complete` | The whole scope was checked in its current state. It may still list errors. | 0 |
| `partial` | Some of the scope was not checked, or not to the end | 3 |
| `stale` | The result may describe an earlier state of the files | 3 |
| `unavailable` | Nothing was checked, for example because no language server is installed | 1 |

There is no telemetry. Calls are recorded locally in JSON, and the dashboard binds only to `127.0.0.1`. `doctor` and `ui` look for a new release at most once a day; set `FASTLSP_NO_UPDATE_CHECK=1` to turn that off.

## Supported language servers

| Language | Servers, in order of preference |
| --- | --- |
| TypeScript, JavaScript | `vtsls`, `typescript-language-server` |
| Python | `basedpyright`, `pyright` |
| Rust | `rust-analyzer`, and `cargo` for `check` |
| Go | `gopls` |

fastlsp uses the servers on your `PATH`. Those that come with a project (`.venv`, `node_modules/.bin`) only run once you have added it to [`trusted_workspaces`](docs/CONFIGURATION.md#trusted-workspaces), because a repository could ship anything under these names.

## Trade-offs

- **It needs an installed language server**, or Cargo for `check` on Rust. fastlsp has no parser or type checker of its own.
- **The first call is cold.** It loads the project: 3.52 s on FastAPI and 13.38 s on ripgrep with 0.7.0 on Windows 11 ([one run each](docs/BENCHMARKS.md#command-line-unchanged-files)). `rust-analyzer` took about 1.5 GB of memory for ripgrep, measured with 0.1.0. Up to six language servers stay warm (`FASTLSP_MAX_SERVERS`), and idle ones exit after 15 minutes (`FASTLSP_IDLE_TIMEOUT_SECS`).
- **A file is not the project.** `check` on a file says nothing about the files that use it. Check a directory, or run the project's own checker and tests before you finish.
- **It is read-only.** fastlsp reports and does not rewrite code.

## Documentation

| Read | To |
| --- | --- |
| [Configuration](docs/CONFIGURATION.md) | Choose language servers, set up clients, tune limits |
| [Benchmarks](docs/BENCHMARKS.md) | See how 0.7.0 was measured and run it yourself |
| [Architecture](ARCHITECTURE.md) | Learn how the CLI, daemon and MCP server fit together |
| [Agent skill](skills/fastlsp/SKILL.md) | Teach a coding agent when to call which tool |
| [AGENTS.md](AGENTS.md) | Work on this repository, as an agent or a person |
| [Contributing](CONTRIBUTING.md) | Send a pull request |
| [Security policy](SECURITY.md) | Report a vulnerability, or read the [threat model](docs/SECURITY.md) with a test for every claim |
| [Changelog](CHANGELOG.md) | See what changed |

## License

[MIT](LICENSE)

- Official MCP Registry: mcp-name: io.github.capysys/fastlsp

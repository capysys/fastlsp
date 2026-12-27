# Benchmarks

Measurements of fastlsp 0.7.0 on four repositories, taken with [`scripts/bench-v070.mjs`](https://github.com/capysys/fastlsp/blob/main/scripts/bench-v070.mjs). The tables are rounded from the raw samples in [`bench/v070-windows.json`](https://github.com/capysys/fastlsp/blob/main/bench/v070-windows.json). Results of older versions are [listed separately](#older-results).

In short: after an edit, fastlsp answers faster than `pyright` and `tsc`, and slower than an incremental `cargo check`. Repeated questions about unchanged files take a few milliseconds over MCP.

The Rust numbers for `check` no longer apply since the development version after 0.7.2, which runs `cargo check --all-targets` for the package of the file instead of asking `rust-analyzer`. On the same machine, with a constant appended to the file before every run and all three commands in turns:

| Package, edited file | Runs | `cargo check` | `cargo check --all-targets` | `fastlsp check` |
| --- | ---: | ---: | ---: | ---: |
| fastlsp, `src/error.rs` | 7 | 2.43 s | 3.64 s | 3.83 s |
| grep-searcher of ripgrep, `src/lib.rs` | 21 | 0.52 s | 0.72 s | 0.89 s |
| fastlsp, unchanged | 7 | 0.30 s | 0.33 s | 0.49 s |
| grep-searcher, unchanged | 7 | 0.18 s | 0.20 s | 0.35 s |

These are medians, and include starting the process. With the same flags, fastlsp adds between 0.16 and 0.2 s to Cargo. A plain `cargo check` takes less because it leaves out tests, examples and benchmarks. The second column was run with `--keep-going --message-format=json`, as fastlsp does.

## Setup

| | |
| --- | --- |
| Date | 2026-12-25 02:21 UTC |
| CPU | Intel Core i7-3770, 3.40 GHz, 4 cores, 8 threads |
| RAM | 15.89 GiB |
| OS | Windows 11 Pro Insider Preview, build 26340, x64 |
| fastlsp | 0.7.0, `cargo build --release --locked`, 1,850,368 bytes |
| fastlsp source | Commit `9300462` plus changes that were not committed yet and are part of the 0.7.0 release |
| Rust | rustc and rust-analyzer 1.100.1 |
| Python | pyright 1.1.414, from the `.venv` of the project |
| TypeScript | typescript-language-server 6.1.0, TypeScript 6.0.3 |
| Go | Not measured, [see below](#go) |
| Runner | Node.js 26.15.1 |

| Repository | Commit | Checked and edited | `outline` | `impact` |
| --- | --- | --- | --- | --- |
| `capysys/fastlsp` | `9300462`, modified | `src/error.rs` | `src/cli.rs` | `src/error.rs FastLspError` |
| `BurntSushi/ripgrep` | `496a9db` | `crates/searcher/src/lib.rs` | `crates/searcher/src/searcher/mod.rs` | `crates/searcher/src/searcher/mod.rs Searcher` |
| `fastapi/fastapi` | `1144dfe` | `fastapi/applications.py` | `fastapi/applications.py` | `fastapi/routing.py APIRouter` |
| `honojs/hono` | `4e045df` | `src/context.ts` | `src/context.ts` | `src/router.ts match` |

Times are median / p95 (nearest rank). Except in the MCP table they include starting the `fastlsp` process, which alone took 35.9 ms / 37.0 ms (`fastlsp --version`, 31 runs).

## Check after an edit

A comment is appended to the file before every run. fastlsp checks the edited file through a warm daemon, 11 runs after 1 warmup run. The baseline checks the whole project or package, 3 runs after 1 warmup run.

| Repository | Baseline | Baseline time | `fastlsp check` | fastlsp is |
| --- | --- | ---: | ---: | ---: |
| fastlsp (Rust) | `cargo check --quiet` | 1.61 s (max 1.64 s) | 2.38 s / 2.49 s | 1.5× slower |
| ripgrep (Rust) | `cargo check --quiet` | 1.35 s (max 1.40 s) | 2.41 s / 2.44 s | 1.8× slower |
| fastapi (Python) | `pyright fastapi` | 8.88 s (max 8.94 s) | 1.69 s / 1.92 s | 5.3× faster |
| hono (TypeScript) | `tsc --noEmit -p tsconfig.build.json` | 1.60 s (max 1.61 s) | 140.6 ms / 169.5 ms | 11.4× faster |

- The two sides do not do the same work: the baseline also finds errors in other files.
- For Rust, `cargo check` wins. It reuses its build cache, and in these projects it was done before fastlsp had an answer from `rust-analyzer`.
- `pyright` runs with the virtual environment activated. It exits with code 1 because it reports errors in this checkout.
- The root `tsconfig.json` of hono contains no files, so a plain `tsc --noEmit` checks nothing. The baseline uses `tsconfig.build.json`, which leaves out the tests.

## Command line, unchanged files

31 runs after 3 warmup runs. The cold column is a single run: the first `check` with no daemon running, until the server has loaded the project.

| Repository | First check, cold | `check` | `outline` | `impact` |
| --- | ---: | ---: | ---: | ---: |
| fastlsp (Rust) | 12.58 s | 43.3 ms / 45.9 ms | 47.0 ms / 48.6 ms | 62.5 ms / 64.0 ms |
| ripgrep (Rust) | 13.38 s | 41.7 ms / 44.1 ms | 47.8 ms / 49.7 ms | 70.0 ms / 72.2 ms |
| fastapi (Python) | 3.52 s | 41.1 ms / 45.1 ms | 52.6 ms / 53.4 ms | 249.6 ms / 280.3 ms |
| hono (TypeScript) | 2.91 s | 45.5 ms / 48.7 ms | 45.8 ms / 47.7 ms | 81.5 ms / 88.8 ms |

`fastlsp daemon --status` took 37.3 ms / 39.7 ms, about as long as starting the process.

## MCP, unchanged files

The same requests as tool calls in one running `fastlsp mcp` process. 31 runs after 3 warmup runs.

| Repository | `check` | `outline` | `impact` |
| --- | ---: | ---: | ---: |
| fastlsp (Rust) | 6.2 ms / 6.6 ms | 9.8 ms / 11.6 ms | 24.7 ms / 25.2 ms |
| ripgrep (Rust) | 4.2 ms / 4.5 ms | 10.6 ms / 11.8 ms | 32.5 ms / 36.8 ms |
| fastapi (Python) | 3.6 ms / 4.1 ms | 14.9 ms / 23.6 ms | 206.1 ms / 295.6 ms |
| hono (TypeScript) | 6.7 ms / 8.0 ms | 8.0 ms / 8.7 ms | 38.7 ms / 40.7 ms |

## Output size

Characters an agent has to read. `outline` is compared with the whole file, `impact` with `git grep -nw <symbol>` in the whole repository. `impact` prints at most 30 references by default, and `--summary-only` prints only the count per file.

| Repository | File | `outline` | `git grep` | `impact` | `impact --summary-only` |
| --- | ---: | ---: | ---: | ---: | ---: |
| fastlsp (Rust) | 25,482 | 3,295 (-87.1%) | 15,252 | 3,393 (-77.8%) | 566 (-96.3%) |
| ripgrep (Rust) | 43,685 | 3,671 (-91.6%) | 9,062 | 2,804 (-69.1%) | 523 (-94.2%) |
| fastapi (Python) | 199,080 | 6,744 (-96.6%) | 116,566 | 4,821 (-95.9%) | 2,325 (-98.0%) |
| hono (TypeScript) | 24,713 | 3,918 (-84.1%) | 46,083 | 2,089 (-95.5%) | 687 (-98.5%) |

## Reproduce

Check out the commits above below one directory, install the dependencies of fastapi and hono, and put the language servers on your `PATH`. The runner needs Node.js and no packages, downloads nothing, and skips what is missing or at another commit.

```bash
cargo build --release --locked
node scripts/bench-v070.mjs --repos /path/to/repos --json target/bench-v070.json
node scripts/bench-v070.mjs --only self --runs 31      # this repository only
```

It stops the running daemon before each repository, keeps its calls out of your statistics, and restores each file it edits. `--no-edit` leaves files alone.

## Go

`go` and `gopls` were not installed on this machine, so there are no Go results. [`scripts/verify-gopls.mjs`](https://github.com/capysys/fastlsp/blob/main/scripts/verify-gopls.mjs) is prepared but has not run against a real `gopls` yet. It creates a small Go module, checks the answers of `doctor`, `check`, `impact` and `outline`, and times them:

```bash
go install golang.org/x/tools/gopls@latest
node scripts/verify-gopls.mjs
```

Without `go` or `gopls` it measures nothing and exits with code 2.

## Older results

These numbers were not measured again in this run and should not be mixed with the tables above. [`bench/RESULTS.md`](https://github.com/capysys/fastlsp/blob/main/bench/RESULTS.md) has their details.

| Measurement | Version | Baseline | fastlsp |
| --- | --- | ---: | ---: |
| Check after an edit, `fastapi/fastapi`, one recorded run on Windows 11 | 0.6.0 | 10.27 s | 1.37 s |
| Repeat check, `colinhacks/zod`, Linux | 0.1.0 | 11.67 s | 84.1 ms |
| `fastlsp daemon --status`, Windows 11 | 0.7.0, earlier build | | 18.7 ms |

Process start dominates the status figure, and Node.js starts processes more slowly than other launchers. Started from Python on the same day, this build took 16.6 ms / 17.1 ms (31 runs), and `fastlsp --version` 15.4 ms / 16.2 ms. These two are not in the JSON file.

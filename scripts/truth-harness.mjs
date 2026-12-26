#!/usr/bin/env node
// Compares what `fastlsp check` and `fastlsp hook` say about broken code with the verdict of the
// compilers: `cargo check`, `tsc` and `pyright`. Looks for false cleans, which are answers that
// report no error although the compiler rejects the code.
//
//   cargo build --release --locked
//   node scripts/truth-harness.mjs [--bin <fastlsp>] [--only rust,typescript,python] [--runs 300]
//        [--workers 3] [--suite cases,regressions] [--rounds 20] [--match <part of the name
//        of regressions>] [--path <dir with servers and compilers>]... [--json <file>]
//
// Every run restores the working code and asks about that, then writes an error and asks at once.
// The channels take turns: `check`, `hook` and the MCP tool. Each worker has its own daemon, so
// yours is neither used nor stopped. The regressions then repeat what once led to a false clean:
// edits during a check, edits that keep the size and time of a file, and special projects.
//
// Exit code 0: no false clean and every answer states its status. 1: the opposite. 2: tools are
// missing for all selected ecosystems, nothing was compared.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { defaultBinary, hardware, median, p95 } from "./lib.mjs";

const { values: opt } = parseArgs({
  options: {
    bin: { type: "string", default: defaultBinary() },
    only: { type: "string", default: "rust,typescript,python" },
    runs: { type: "string", default: "300" },
    workers: { type: "string", default: "3" },
    suite: { type: "string", default: "cases,regressions" },
    match: { type: "string", default: "" },
    rounds: { type: "string", default: "20" },
    path: { type: "string", multiple: true, default: [] },
    json: { type: "string" },
  },
});
const RUNS = Number(opt.runs);
const WORKERS = Number(opt.workers);
const ROUNDS = Number(opt.rounds);
for (const [name, value] of Object.entries({ RUNS, WORKERS, ROUNDS })) {
  if (!Number.isInteger(value) || value < 1) throw new Error(`--${name.toLowerCase()} must be a positive integer`);
}
const BINARY = path.resolve(opt.bin);
if (!fs.existsSync(BINARY)) throw new Error(`${BINARY} not found, run: cargo build --release --locked`);
const WINDOWS = process.platform === "win32";
const SEARCH_PATH = [...opt.path.map((dir) => path.resolve(dir)), process.env.PATH ?? process.env.Path ?? ""].join(path.delimiter);
// Unix sockets need a path of at most about 100 bytes, which the default `TMPDIR` of macOS uses up.
const RUNTIME = WINDOWS ? null : fs.mkdtempSync("/tmp/fastlsp-");
let runtimes = 0;
const STATUS_BY_EXIT = { 0: ["complete"], 1: ["unavailable"], 3: ["partial", "stale"] };

function find(name) {
  for (const dir of SEARCH_PATH.split(path.delimiter)) {
    const file = path.join(dir, WINDOWS ? `${name}.exe` : name);
    if (dir && fs.existsSync(file)) return file;
  }
  return null;
}

/** `tsc` is a script, which Windows can only start through a shell. Its package lies next to it. */
function findTsc() {
  for (const dir of SEARCH_PATH.split(path.delimiter)) {
    for (const file of [path.join(dir, "..", "typescript", "bin", "tsc"), path.join(dir, "..", "lib", "node_modules", "typescript", "bin", "tsc")]) {
      if (dir && fs.existsSync(file)) return file;
    }
  }
  return null;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function exec(program, args, { cwd, env }) {
  return new Promise((resolve, reject) => {
    const start = process.hrtime.bigint();
    const child = spawn(program, args, { cwd, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (chunk) => (stdout += chunk));
    child.stderr.setEncoding("utf8").on("data", (chunk) => (stderr += chunk));
    child.on("error", reject);
    child.on("close", (code) => resolve({ code, stdout: stdout.replaceAll("\r\n", "\n"), stderr, ms: Number(process.hrtime.bigint() - start) / 1e6 }));
  });
}

// --- Ecosystems ----------------------------------------------------------------------------------
//
// `base` compiles. Each case overwrites some files, names what is asked about, and has the class of
// error that the compiler reports. `hint` is added to the target in every second run: harmless code
// about which servers have something to say at once, long before the compiler does.

const RUST_USER = "use crate::price::total;\n\npub fn sum(items: &[i64]) -> i64 {\n    items.iter().map(|item| total(*item)).sum()\n}\n";
const RUST_PRICE = "pub fn total(net: i64) -> i64 {\n    net + net / 5\n}\n";
const rust = (body) => ({ "src/cart.rs": `${RUST_USER}\n${body}\n` });
const RUST = {
  tools: { "rust-analyzer": find("rust-analyzer"), cargo: find("cargo") },
  base: {
    "Cargo.toml": '[package]\nname = "shop"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n',
    "src/lib.rs": "pub mod cart;\npub mod price;\n",
    "src/cart.rs": RUST_USER,
    "src/price.rs": RUST_PRICE,
    "tests/sums.rs": "#[test]\nfn sums() {\n    assert_eq!(shop::cart::sum(&[100]), 120);\n}\n",
  },
  target: "src/cart.rs",
  hint: `\n#[cfg(target_os = "${process.platform === "darwin" ? "linux" : "macos"}")]\npub fn elsewhere() {}\n`,
  cases: [
    { name: "E0382 use after move", files: rust("pub fn a(name: String) -> usize {\n    let other = name;\n    name.len() + other.len()\n}") },
    { name: "E0502 borrow conflict", files: rust("pub fn a(mut v: Vec<i64>) -> i64 {\n    let first = &v[0];\n    v.push(1);\n    *first\n}") },
    { name: "E0505 move out of borrow", files: rust("pub fn a(s: String) -> usize {\n    let r = &s;\n    drop(s);\n    r.len()\n}") },
    { name: "E0597 lifetime", files: rust("pub fn a() -> usize {\n    let r;\n    {\n        let s = String::new();\n        r = &s;\n    }\n    r.len()\n}") },
    { name: "E0308 mismatched types", files: rust("pub fn a() -> i64 {\n    \"text\"\n}") },
    { name: "E0277 missing trait", files: rust("pub struct S;\npub fn a() -> String {\n    S.to_string();\n    format!(\"{}\", S)\n}") },
    { name: "E0425 unknown name", files: rust("pub fn a() -> i64 {\n    missing\n}") },
    { name: "E0432 unknown import", files: rust("pub use crate::nowhere::Thing;") },
    { name: "syntax error", files: rust("pub fn a( -> i64 { 1 }") },
    { name: "denied lint", files: rust("#[deny(unused_variables)]\npub fn a() {\n    let unused = 1;\n}") },
    { name: "error in unit test", files: rust("#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let s = String::new();\n        drop(s);\n        assert!(s.is_empty());\n    }\n}") },
    { name: "callee changed, caller asked", files: { "src/price.rs": "pub fn total(net: i64, tax: i64) -> i64 {\n    net + tax\n}\n" } },
    { name: "callee changed, callee asked", files: { "src/price.rs": "pub fn total(net: i64, tax: i64) -> i64 {\n    net + tax\n}\n" }, target: "src/price.rs", project: true },
    { name: "error in integration test, directory", files: { "tests/sums.rs": "#[test]\nfn sums() {\n    let v = vec![1];\n    drop(v);\n    assert_eq!(v.len(), 1);\n}\n" }, target: ".", directory: true },
    { name: "unresolvable manifest", files: { "Cargo.toml": '[package]\nname = "shop"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n\n[dependencies]\nnope = { path = "../nope" }\n' }, project: true },
    { name: "syntax error in manifest", files: { "Cargo.toml": '[package]\nname = "shop"\nversion = 0.1.0\nedition = "2021"\n' }, project: true },
    { name: "error without location", files: { "src/bin/tool.rs": "#![no_std]\n#![no_main]\n" }, target: "src/bin/tool.rs", project: true },
  ],
  async compile(dir, env) {
    const args = ["check", "--workspace", "--all-targets", "--keep-going", "--message-format=json", "--target-dir", path.join(dir, "..", "oracle-target")];
    const done = await exec(this.tools.cargo, args, { cwd: dir, env });
    const errors = [];
    for (const line of done.stdout.split("\n").filter((text) => text.startsWith("{"))) {
      const { reason, message } = JSON.parse(line);
      const span = message?.spans?.find((candidate) => candidate.is_primary);
      if (reason === "compiler-message" && message.level === "error" && span) {
        errors.push({ file: span.file_name.replaceAll("\\", "/"), code: message.code?.code ?? "" });
      }
    }
    return { rejected: done.code !== 0, errors };
  },
};

const TS_USER = 'import { total } from "./price";\n\nexport function sum(items: number[]): number {\n  return items.reduce((all, item) => all + total(item), 0);\n}\n';
const ts = (body) => ({ "src/cart.ts": `${TS_USER}\n${body}\n` });
const TYPESCRIPT = {
  tools: { "typescript-language-server": findTsServer(), tsc: findTsc() },
  base: {
    "package.json": '{ "name": "shop", "private": true }\n',
    "tsconfig.json": '{ "compilerOptions": { "strict": true, "noEmit": true, "module": "esnext", "moduleResolution": "bundler", "types": [] }, "include": ["src"] }\n',
    "src/index.ts": "export const version = 1;\n",
    "src/cart.ts": TS_USER,
    "src/price.ts": "export function total(net: number): number {\n  return net * 1.2;\n}\n",
  },
  target: "src/cart.ts",
  hint: "\nexport function hinted(unused: number): void {}\n",
  cases: [
    { name: "TS2322 wrong type", files: ts('export const a: number = "text";') },
    { name: "TS2345 wrong argument", files: ts('export const a = total("text");') },
    { name: "TS2339 unknown property", files: ts("export const a = total(1).nope;") },
    { name: "TS2304 unknown name", files: ts("export const a = missing;") },
    { name: "TS2307 unknown module", files: ts('export { a } from "./nowhere";') },
    { name: "TS7006 implicit any", files: ts("export function a(x) {\n  return x;\n}") },
    { name: "TS2532 maybe undefined", files: ts("export const a = [1].find((x) => x > 1).toFixed();") },
    { name: "TS2554 missing argument", files: ts("export const a = total();") },
    { name: "syntax error", files: ts("export const a = ;") },
    { name: "callee changed, caller asked", files: { "src/price.ts": "export function total(net: number, tax: number): number {\n  return net + tax;\n}\n" } },
    { name: "error in one file, directory", files: ts('export const a: number = "text";'), target: ".", directory: true },
    { name: "callee changed, directory", files: { "src/price.ts": "export function total(net: number): string {\n  return `${net}`;\n}\n" }, target: "src", directory: true },
    { name: "extended tsconfig missing", files: { "tsconfig.json": '{ "extends": "./missing.json", "compilerOptions": { "noEmit": true, "strict": false, "types": [] }, "include": ["src"] }\n', ...ts("export function a(x) {\n  return x;\n}") }, project: true },
    { name: "extended tsconfig broken", files: { "tsconfig.json": '{ "extends": "./base.json", "include": ["src"] }\n', "base.json": '{ "compilerOptions": { "noEmit": true, "strict": tru, "types": [] } }\n' }, project: true },
    { name: "unknown option in tsconfig", files: { "tsconfig.json": '{ "compilerOptions": { "noEmit": true, "strikt": true, "types": [] }, "include": ["src"] }\n' }, project: true },
  ],
  async compile(dir, env) {
    const done = await exec(process.execPath, [this.tools.tsc, "-p", ".", "--pretty", "false"], { cwd: dir, env });
    const errors = [...done.stdout.matchAll(/^(\S+?)\(\d+,\d+\): error TS(\d+)/gm)].map(([, file, code]) => ({ file, code }));
    return { rejected: done.code !== 0, errors };
  },
};

function findTsServer() {
  for (const dir of SEARCH_PATH.split(path.delimiter)) {
    const file = path.join(dir, WINDOWS ? "typescript-language-server.cmd" : "typescript-language-server");
    if (dir && fs.existsSync(file)) return file;
  }
  return null;
}

const PY_USER = "from price import total\n\n\ndef sum_all(items: list[int]) -> int:\n    return sum(total(item) for item in items)\n";
const py = (body) => ({ "cart.py": `${PY_USER}\n\n${body}\n` });
const PYTHON = {
  tools: { "pyright-langserver": find("pyright-langserver"), pyright: find("pyright") },
  base: {
    "pyproject.toml": '[project]\nname = "shop"\nversion = "0.1.0"\n\n[tool.pyright]\ntypeCheckingMode = "standard"\n',
    "main.py": "VERSION = 1\n",
    "cart.py": PY_USER,
    "price.py": "def total(net: int) -> int:\n    return net * 2\n",
  },
  target: "cart.py",
  hint: "\n\ndef hinted(unused: int) -> None:\n    import os\n",
  cases: [
    { name: "reportAssignmentType", files: py('a: int = "text"') },
    { name: "reportArgumentType", files: py('a = total("text")') },
    { name: "reportCallIssue", files: py("a = total()") },
    { name: "reportReturnType", files: py('def a() -> int:\n    return "text"') },
    { name: "reportAttributeAccessIssue", files: py("a = total(1).nope") },
    { name: "reportUndefinedVariable", files: py("a = missing") },
    { name: "reportMissingImports", files: py("import nowhere_to_be_found") },
    { name: "reportOptionalMemberAccess", files: py("def a(x: str | None) -> str:\n    return x.upper()") },
    { name: "reportIndexIssue", files: py("a = total(1)[0]") },
    { name: "syntax error", files: py("def a(:\n    pass") },
    { name: "callee changed, caller asked", files: { "price.py": "def total(net: int) -> str:\n    return str(net)\n" } },
    { name: "error in one file, directory", files: py('a: int = "text"'), target: ".", directory: true },
    { name: "callee changed, directory", files: { "price.py": "def total(net: int, tax: int) -> int:\n    return net + tax\n" }, target: ".", directory: true },
    { name: "broken pyproject", files: { "pyproject.toml": '[project]\nname = "shop"\nversion = "0.1.0"\n\n[tool.pyright]\ntypeCheckingMode = strict\n' }, project: true },
  ],
  async compile(dir, env) {
    const done = await exec(this.tools.pyright, ["--outputjson", "-p", "."], { cwd: dir, env });
    const errors = [];
    if (done.stdout.trimStart().startsWith("{")) {
      for (const item of JSON.parse(done.stdout).generalDiagnostics) {
        if (item.severity === "error") errors.push({ file: path.relative(fs.realpathSync.native(dir), item.file).replaceAll("\\", "/"), code: item.rule ?? "" });
      }
    }
    return { rejected: done.code !== 0, errors };
  },
};

const ECOSYSTEMS = { rust: RUST, typescript: TYPESCRIPT, python: PYTHON };

// --- Asking fastlsp ------------------------------------------------------------------------------

/** A project with a daemon of its own. */
class Worker {
  constructor(ecosystem, index, temp) {
    this.ecosystem = ecosystem;
    // Projects below directories that are normally ignored are no different from others.
    this.dir = path.join(temp, `${index}`, index % 2 ? "build" : "work", "shop");
    this.folder = index % 2 ? "build" : "work";
    fs.mkdirSync(this.dir, { recursive: true });
    this.dir = fs.realpathSync.native(this.dir);
    const home = path.join(temp, `${index}`, "home");
    fs.mkdirSync(home);
    // The IPC endpoint is derived from the user name on Windows and from the runtime directory on
    // Unix. Cargo and rustup keep using the real home.
    // Two harnesses at the same time must not answer for each other, so the name is unique.
    const user = `${path.basename(path.dirname(temp))}-${path.basename(temp)}-${index}`;
    const realHome = os.homedir();
    this.toolEnv = { ...process.env, CARGO_HOME: process.env.CARGO_HOME ?? path.join(realHome, ".cargo"), RUSTUP_HOME: process.env.RUSTUP_HOME ?? path.join(realHome, ".rustup") };
    for (const name of Object.keys(this.toolEnv)) if (name.toUpperCase() === "PATH") delete this.toolEnv[name];
    this.toolEnv.PATH = SEARCH_PATH;
    this.env = { ...this.toolEnv, USERNAME: user, USER: user, HOME: home, XDG_RUNTIME_DIR: RUNTIME ? path.join(RUNTIME, `${runtimes++}`) : home, LOCALAPPDATA: home, APPDATA: home, FASTLSP_STATS_PATH: path.join(home, "stats.json"), FASTLSP_NO_UPDATE_CHECK: "1", FASTLSP_CLIENT: "truth-harness" };
    delete this.env.XDG_CONFIG_HOME;
    delete this.env.XDG_CACHE_HOME;
  }

  /**
   * Writes the working code with `files` on top, touching only what differs. With `time`, this is
   * when all of them seem to have been written.
   */
  write(files, time) {
    const wanted = { ...this.ecosystem.base, ...files };
    for (const name of this.written ?? []) if (!(name in wanted)) fs.rmSync(path.join(this.dir, name));
    this.written = Object.keys(wanted);
    for (const [name, text] of Object.entries(wanted)) {
      const file = path.join(this.dir, name);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      if (!fs.existsSync(file) || fs.readFileSync(file, "utf8") !== text) {
        fs.writeFileSync(file, text);
        if (time) fs.utimesSync(file, time, time);
      }
    }
  }

  async ask(channel, target) {
    if (channel === "mcp") return this.askMcp(target);
    const args = channel === "hook" ? ["hook", "--file", target] : ["check", target];
    const { code, stdout, stderr, ms } = await exec(BINARY, args, { cwd: this.dir, env: this.env });
    return { code, text: stdout.trim(), stderr: stderr.trim(), ms };
  }

  async askMcp(target) {
    if (!this.mcp) {
      const child = spawn(BINARY, ["mcp"], { cwd: this.dir, env: this.env, stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
      this.mcp = { child, id: 0, waiting: new Map() };
      let buffer = "";
      child.stdout.setEncoding("utf8").on("data", (chunk) => {
        buffer += chunk;
        for (let end; (end = buffer.indexOf("\n")) >= 0; buffer = buffer.slice(end + 1)) {
          const message = JSON.parse(buffer.slice(0, end));
          this.mcp.waiting.get(message.id)?.(message);
        }
      });
    }
    const start = process.hrtime.bigint();
    const id = ++this.mcp.id;
    const reply = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("no answer from the MCP server")), 90_000);
      this.mcp.waiting.set(id, (message) => {
        clearTimeout(timer);
        resolve(message);
      });
      this.mcp.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "check", arguments: { path: target } } })}\n`);
    });
    return { code: null, isError: reply.result.isError, text: reply.result.content[0].text.trim(), stderr: "", ms: Number(process.hrtime.bigint() - start) / 1e6 };
  }

  async close() {
    this.mcp?.child.stdin.end();
    await exec(BINARY, ["stop"], { cwd: this.dir, env: this.env });
  }
}

/** Reads an answer of any version. Before 0.7.2, no output or exit code 0 without errors meant clean. */
function interpret(channel, answer) {
  const { code, text } = answer;
  const status = text.match(channel === "hook" ? /^\[fastlsp\] (\w+): / : /\[status: (\w+)/)?.[1] ?? null;
  const reported = channel === "hook" ? [...text.matchAll(/^ {2}(L\d+:\d+|\d+ errors? in other files)/gm)].length : [...text.matchAll(/^\[error\] /gm)].length;
  const codes = new Set([...text.matchAll(/^\[error\] .*?:\d+:\d+ \(([^)]+)\)/gm)].map(([, found]) => found));
  const incomplete = status ? status !== "complete" : code === 3 || answer.isError || (code !== 0 && code !== null) || text.includes("still indexing");
  const consistent = Boolean(status) && (code === null || STATUS_BY_EXIT[code]?.includes(status)) && (channel === "hook" || status === "unavailable" || text.includes("| scope: "));
  return { status, reported, codes, clean: !incomplete && reported === 0, complete: !incomplete, declared: consistent };
}

const CHANNELS = ["check", "hook", "mcp"];

async function runEcosystem(name, temp) {
  const ecosystem = ECOSYSTEMS[name];
  const missing = Object.entries(ecosystem.tools).filter(([, file]) => !file);
  if (missing.length) {
    console.error(`SKIPPED ${name}: ${missing.map(([tool]) => tool).join(", ")} not found`);
    return null;
  }
  const root = path.join(temp, name);
  fs.mkdirSync(root);

  // The verdict of the compiler on every variant of every case. It does not depend on the run.
  const plan = ecosystem.cases.flatMap((scenario) => [false, true].map((hinted) => ({ scenario, hinted })));
  const oracle = new Worker(ecosystem, 99, root);
  oracle.write({});
  const working = await ecosystem.compile(oracle.dir, oracle.toolEnv);
  assert.ok(!working.rejected, `the compiler rejects the working ${name} code`);
  for (const step of plan) {
    const target = step.scenario.target ?? ecosystem.target;
    step.target = target;
    step.files = { ...step.scenario.files };
    if (step.hinted && !step.scenario.directory) step.files[target] = (step.files[target] ?? ecosystem.base[target]) + ecosystem.hint;
    oracle.write(step.files);
    step.truth = await ecosystem.compile(oracle.dir, oracle.toolEnv);
    assert.ok(step.truth.rejected, `the compiler accepts ${name}: ${step.scenario.name}`);
    const located = step.truth.errors.filter(({ file }) => step.scenario.directory || file === target);
    assert.ok(step.scenario.project || located.length, `no error in ${target} for ${name}: ${step.scenario.name}`);
    step.expected = new Set(located.map(({ code }) => code).filter(Boolean));
  }
  const cleanHinted = { [ecosystem.target]: ecosystem.base[ecosystem.target] + ecosystem.hint };
  oracle.write(cleanHinted);
  assert.ok(!(await ecosystem.compile(oracle.dir, oracle.toolEnv)).rejected, `the hint breaks ${name}`);

  const records = [];
  let next = 0;
  const work = async (index) => {
    const worker = new Worker(ecosystem, index, root);
    worker.write({});
    try {
      // Loading the project may take longer than one call waits. That is reported, but not of
      // interest here.
      const deadline = Date.now() + 180_000;
      while (interpret("check", await worker.ask("check", ecosystem.target)).status !== "complete" && Date.now() < deadline) {
        const again = await worker.ask("check", ecosystem.target);
        if (again.code === 0) break;
      }
      for (let run; (run = next++) < RUNS; ) {
        const step = plan[run % plan.length];
        const round = Math.floor(run / plan.length);
        // The hook is only about files.
        const channel = step.scenario.directory ? ["check", "mcp"][round % 2] : CHANNELS[(run + round) % CHANNELS.length];
        worker.write(run % 2 ? cleanHinted : {});
        const before = await worker.ask(channel, step.target === "src/bin/tool.rs" ? ecosystem.target : step.target);
        records.push({ kind: "working", class: "working code", channel, ...interpret(channel, before), ms: before.ms, text: before.text });
        worker.write(step.files);
        const answer = await worker.ask(channel, step.target);
        const seen = interpret(channel, answer);
        const missed = channel !== "hook" && seen.complete && !seen.clean ? [...step.expected].filter((code) => !seen.codes.has(code)) : [];
        records.push({ kind: "broken", class: step.scenario.name, hinted: step.hinted, folder: worker.folder, channel, ...seen, missed, ms: answer.ms, text: answer.text });
      }
    } finally {
      await worker.close();
    }
  };
  await Promise.all(Array.from({ length: Math.min(WORKERS, RUNS) }, (_, index) => work(index)));
  return summarize(name, records);
}

function summarize(name, records) {
  const broken = records.filter(({ kind }) => kind === "broken");
  const working = records.filter(({ kind }) => kind === "working");
  const count = (list, test) => list.filter(test).length;
  const classes = [...new Set(broken.map((record) => record.class))].map((label) => {
    const own = broken.filter((record) => record.class === label);
    return { class: label, runs: own.length, false_clean: count(own, (r) => r.clean), missed_codes: count(own, (r) => r.missed.length), complete: count(own, (r) => r.complete), not_complete: count(own, (r) => !r.complete), median_ms: Math.round(median(own.map(({ ms }) => ms))) };
  });
  const result = {
    ecosystem: name,
    runs: broken.length,
    by_channel: Object.fromEntries(CHANNELS.map((channel) => [channel, { runs: count(broken, (r) => r.channel === channel), false_clean: count(broken, (r) => r.channel === channel && r.clean) }])),
    by_folder: Object.fromEntries(["work", "build"].map((folder) => [folder, { runs: count(broken, (r) => r.folder === folder), false_clean: count(broken, (r) => r.folder === folder && r.clean) }])),
    with_hint: { runs: count(broken, (r) => r.hinted), false_clean: count(broken, (r) => r.hinted && r.clean) },
    false_clean: count(broken, (r) => r.clean),
    missed_codes: count(broken, (r) => r.missed.length),
    working_runs: working.length,
    false_alarms: count(working, (r) => r.complete && r.reported > 0),
    working_not_complete: count(working, (r) => !r.complete),
    answers_without_status: count(records, (r) => !r.declared),
    median_ms: Math.round(median(records.map(({ ms }) => ms))),
    p95_ms: Math.round(p95(records.map(({ ms }) => ms))),
    classes,
    examples: records.filter((r) => (r.kind === "broken" ? r.clean || r.missed.length : !r.complete || r.reported) || !r.declared).slice(0, 12).map(({ class: label, channel, text }) => ({ class: label, channel, text: text.slice(0, 400) })),
  };
  // Answering "partial" to everything would be honest but useless.
  result.pass = result.false_clean === 0 && result.missed_codes === 0 && result.false_alarms === 0 && result.answers_without_status === 0 && result.working_not_complete <= working.length * 0.02;
  return result;
}

// --- Regressions -----------------------------------------------------------------------------------
//
// Each one reproduces a way in which an answer was once clean although the code was broken, with a
// project of its own. Every round asks about the working code, breaks it and asks again.
//
// `warm` is asked about in every round while the code works, so that those files are open in the
// server. `frozen` gives all files the same time of modification, whatever is written to them, like
// tools that restore it or a file system that only knows full seconds. Together with an edit that
// keeps the size, nothing but the content tells that a file has changed.
//
// `concurrent` edits the code `editAfter` milliseconds into a check, and a bit later every round.
// With `followed`, two more checks begin right before and after the edit.
//
// `busy` makes every check take at least `BUSY_MS`, however fast the machine is, by passing `fresh`
// the amount of work. Otherwise checks end before the edit, and no answer is about the broken code.
//
// `slowLog` delays the log of the server by that many milliseconds.

const FROZEN_TIME = new Date("2026-01-01T00:00:00Z");

/** Answers are about the code at the time of the answer, give or take the end of the process. */
const ANSWER_DELAY_MS = 250;

/** Keep the compiler busy for about a second after it has read all files. `seed` defeats caches. */
const slowRust = (seed) => `pub const SLOW: u64 = {\n    let mut x = ${seed}u64;\n    let mut i = 0;\n    while i < 100_000 {\n        x = x.wrapping_mul(31).wrapping_add(i);\n        i += 1;\n    }\n    x\n};\n`;

/** Later than the last edit during a check by more than `ANSWER_DELAY_MS`. */
const BUSY_MS = 800;

const slowTypeScript = (seed, copies = 1) => `type Orders<T extends string, U extends string = T> = [T] extends [never] ? "" : U extends U ? \`\${U}\${Orders<Exclude<T, U>>}\` : never;\nexport type Slow = [${Array.from({ length: copies }, (_, copy) => `Orders<"a" | "b" | "c" | "d" | "e" | "f" | "g" | "${seed}-${copy}">`).join(", ")}];\n`;

const RUST_CRATE = (name) => `[package]\nname = "${name}"\nversion = "0.1.0"\nedition = "2021"\n`;
const RUST_MEMBERS = {
  "Cargo.toml": '[workspace]\nresolver = "2"\nmembers = ["a", "b"]\n',
  "a/Cargo.toml": RUST_CRATE("a"),
  "a/src/lib.rs": "pub fn a() -> i64 {\n    1\n}\n",
  "b/Cargo.toml": RUST_CRATE("b"),
  "b/src/lib.rs": "pub fn b() -> i64 {\n    2\n}\n",
  "b/tests/uses.rs": "#[test]\nfn uses() {\n    assert_eq!(b::b(), 2);\n}\n",
};
const TS_RATE = { fine: "export const rate: number = 12345;\n", broken: 'export const rate: string = "123";\n' };
const TS_RATE_USER = (from) => `import { rate } from "${from}";\n\nexport const price: number = rate;\n`;
const PY_RATE = { fine: "def rate(net: int) -> int:\n    return 100\n", broken: 'def rate(net: int) -> str:\n    return "a"\n' };
const PY_RATE_USER = "from rates import rate\n\nprice: int = rate(1)\n";
const withoutSources = ({ base }, suffix) => Object.fromEntries(Object.entries(base).filter(([name]) => !name.endsWith(suffix)));

const REGRESSIONS = [
  {
    ecosystem: "rust",
    name: "edit while the compiler runs for another check",
    base: { ...RUST.base, "src/lib.rs": "pub mod cart;\npub mod price;\npub mod slow;\n" },
    fresh: (seed) => ({ "src/slow.rs": slowRust(seed) }),
    broken: rust("pub fn a(s: String) -> usize {\n    drop(s);\n    s.len()\n}"),
    target: "src/cart.rs",
    concurrent: true,
    followed: true,
    editAfter: 500,
  },
  {
    ecosystem: "rust",
    name: "edit of another file while its directory is checked",
    base: { ...RUST.base, "src/lib.rs": "pub mod cart;\npub mod price;\npub mod slow;\n" },
    fresh: (seed) => ({ "src/slow.rs": slowRust(seed) }),
    broken: { "src/price.rs": RUST_PRICE.replace("net + net / 5", "let text = String::new();\n    drop(text);\n    text.len() as i64") },
    target: ".",
    concurrent: true,
    editAfter: 600,
  },
  ...["src", "src/build", "src/dist"].map((folder) => ({
    ecosystem: "typescript",
    name: `edit of a closed dependency in ${folder} during a check`,
    base: { ...withoutSources(TYPESCRIPT, ".ts"), [`${folder}/rates.ts`]: TS_RATE.fine, "src/user.ts": `import type { Slow } from "./slow";\n${TS_RATE_USER(`./${folder.slice(4)}/rates`.replace("//", "/"))}export const slow = (order: Slow): readonly string[] => order;\nexport const wrong = (order: Slow): Slow | 1 => order;\n` },
    fresh: (seed, copies) => ({ "src/slow.ts": slowTypeScript(seed, copies) }),
    busy: true,
    broken: { [`${folder}/rates.ts`]: TS_RATE.broken },
    target: "src/user.ts",
    concurrent: true,
    editAfter: 100,
  })),
  { ecosystem: "rust", name: "workspace without git, error in a test of another crate", base: RUST_MEMBERS, broken: { "b/tests/uses.rs": '#[test]\nfn uses() {\n    let two: i64 = "2";\n    assert_eq!(b::b(), two);\n}\n' }, target: "." },
  { ecosystem: "rust", name: "workspace without git, errors in both crates", base: RUST_MEMBERS, broken: { "a/src/lib.rs": 'pub fn a() -> i64 {\n    "1"\n}\n', "b/src/lib.rs": "pub fn b() -> i64 {\n    missing\n}\n" }, target: "." },
  { ecosystem: "rust", name: "edit of the same size", base: { ...RUST.base, "src/price.rs": "pub fn total(net: i64) -> i64 {\n    net + 10\n}\n" }, broken: { "src/price.rs": 'pub fn total(net: i64) -> i64 {\n    net + ""\n}\n' }, target: "src/price.rs" },
  { ecosystem: "rust", name: "error without location, log of the server delayed", base: { ...RUST.base, "src/bin/tool.rs": "fn main() {}\n" }, broken: { "src/bin/tool.rs": "#![no_std]\n#![no_main]\n" }, target: "src/cart.rs", slowLog: 2000 },
  { ecosystem: "typescript", name: "function deleted that is still used", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/tax.ts": "export const due = tax();\n\n// Since 2026\n\nexport function tax(): number {\n  return 1;\n}\n" }, broken: { "src/tax.ts": "export const due = tax();\n" }, target: "src/tax.ts" },
  { ecosystem: "typescript", name: "same size and time, file itself", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": "export const rate: number = 12345;\n" }, broken: { "src/rates.ts": 'export const rate: number = "123";\n' }, target: "src/rates.ts", frozen: true },
  { ecosystem: "typescript", name: "same size and time, open dependency", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./rates") }, broken: { "src/rates.ts": TS_RATE.broken }, target: "src/user.ts", warm: ["src/rates.ts"], frozen: true },
  { ecosystem: "typescript", name: "same size and time, closed dependency", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./rates") }, broken: { "src/rates.ts": TS_RATE.broken }, target: "src/user.ts", frozen: true },
  { ecosystem: "typescript", name: "closed dependency", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./rates") }, broken: { "src/rates.ts": TS_RATE.broken }, target: "src/user.ts" },
  { ecosystem: "typescript", name: "closed dependency below a folder named build", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/build/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./build/rates") }, broken: { "src/build/rates.ts": TS_RATE.broken }, target: "src/user.ts" },
  { ecosystem: "typescript", name: "closed dependency below a folder named dist", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/dist/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./dist/rates") }, broken: { "src/dist/rates.ts": TS_RATE.broken }, target: "src/user.ts" },
  { ecosystem: "python", name: "same size and time, file itself", base: { ...withoutSources(PYTHON, ".py"), "rates.py": "rate: int = 12345\n" }, broken: { "rates.py": 'rate: int = "123"\n' }, target: "rates.py", frozen: true },
  { ecosystem: "python", name: "same size and time, open dependency", base: { ...withoutSources(PYTHON, ".py"), "rates.py": PY_RATE.fine, "user.py": PY_RATE_USER }, broken: { "rates.py": PY_RATE.broken }, target: "user.py", warm: ["rates.py"], frozen: true },
  { ecosystem: "python", name: "same size and time, closed dependency", base: { ...withoutSources(PYTHON, ".py"), "rates.py": PY_RATE.fine, "user.py": PY_RATE_USER }, broken: { "rates.py": PY_RATE.broken }, target: "user.py", frozen: true },
];

/** Puts a `rust-analyzer` first on the path whose log arrives later than its messages. */
function delayLog(worker, server, delay) {
  const bin = path.join(worker.dir, "..", "slow-log");
  fs.mkdirSync(bin);
  const script = path.join(bin, "proxy.mjs");
  fs.writeFileSync(
    script,
    `import { spawn } from "node:child_process";
const child = spawn(${JSON.stringify(server)}, process.argv.slice(2), { stdio: ["inherit", "inherit", "pipe"], windowsHide: true });
child.stderr.on("data", (chunk) => setTimeout(() => process.stderr.write(chunk), ${delay}));
child.on("close", (code) => setTimeout(() => process.exit(code ?? 1), ${2 * delay}));
`,
  );
  if (WINDOWS) {
    fs.writeFileSync(path.join(bin, "rust-analyzer.cmd"), `@"${process.execPath}" "${script}" %*\r\n`);
  } else {
    fs.writeFileSync(path.join(bin, "rust-analyzer"), `#!/bin/sh\nexec '${process.execPath}' '${script}' "$@"\n`, { mode: 0o755 });
  }
  worker.env.PATH = [bin, worker.env.PATH].join(path.delimiter);
}

async function runRegression(regression, index, temp) {
  const ecosystem = ECOSYSTEMS[regression.ecosystem];
  if (Object.values(ecosystem.tools).some((file) => !file)) return null;
  const { target, frozen, fresh = () => ({}) } = regression;
  const scenario = { ...ecosystem, base: regression.base };
  const time = frozen ? FROZEN_TIME : undefined;
  const root = path.join(temp, `regression-${index}`);
  fs.mkdirSync(root);

  const oracle = new Worker(scenario, 98, root);
  oracle.write(fresh(0));
  assert.ok(!(await ecosystem.compile.call(ecosystem, oracle.dir, oracle.toolEnv)).rejected, `the compiler rejects the working code of: ${regression.name}`);
  oracle.write({ ...fresh(0), ...regression.broken });
  const truth = await ecosystem.compile.call(ecosystem, oracle.dir, oracle.toolEnv);
  assert.ok(truth.rejected, `the compiler accepts: ${regression.name}`);
  const isDirectory = target === ".";
  const expected = new Set(truth.errors.filter(({ file }) => isDirectory || file === target).map(({ code }) => code).filter(Boolean));
  if (frozen || regression.name.includes("same size")) {
    for (const [name, text] of Object.entries(regression.broken)) assert.equal(text.length, regression.base[name].length, `${regression.name}: the edit changes the size`);
  }

  const worker = new Worker(scenario, index, root);
  if (regression.slowLog) delayLog(worker, ecosystem.tools["rust-analyzer"], regression.slowLog);
  const started = Date.now();
  const result = { ecosystem: regression.ecosystem, regression: regression.name, answers: 0, false_clean: 0, missed_codes: 0, false_alarms: 0, complete: 0, working_not_complete: 0, examples: [] };
  const judge = (answer, channel = "check") => {
    const seen = interpret(channel, answer);
    const missed = seen.complete && !seen.clean && [...expected].some((code) => !seen.codes.has(code));
    result.answers++;
    result.complete += Number(seen.complete);
    result.false_clean += Number(seen.clean);
    result.missed_codes += Number(missed);
    if ((seen.clean || missed) && result.examples.length < 3) result.examples.push(answer.text.slice(0, 400));
  };
  try {
    worker.write(fresh(0), time);
    const deadline = Date.now() + 120_000;
    while ((await worker.ask("check", target)).code !== 0 && Date.now() < deadline);
    let effort = 1;
    for (let attempt = 1; regression.busy && attempt <= 8; attempt++) {
      worker.write(fresh(-attempt, effort), time);
      const { ms } = await worker.ask("check", target);
      if (ms >= BUSY_MS) break;
      effort += Math.ceil((effort * (BUSY_MS - ms)) / ms);
    }
    for (let round = 1; round <= ROUNDS; round++) {
      const working = fresh(round, effort);
      worker.write(working, time);
      if (regression.concurrent) {
        const ask = async () => ({ ...(await worker.ask("check", target)), at: Date.now() });
        // This one makes the compiler read the working code.
        const asked = [ask()];
        await sleep(regression.editAfter + (round % 6) * 40);
        if (regression.followed) asked.push(ask());
        await sleep((round % 5) * 12);
        worker.write({ ...working, ...regression.broken }, time);
        const edited = Date.now();
        if (regression.followed) asked.push(ask());
        for (const answer of await Promise.all(asked)) if (answer.at > edited + ANSWER_DELAY_MS) judge(answer);
        continue;
      }
      for (const file of [...(regression.warm ?? []), target]) {
        const seen = interpret("check", await worker.ask("check", file));
        result.working_not_complete += Number(!seen.complete);
        result.false_alarms += Number(seen.complete && seen.reported > 0);
      }
      worker.write({ ...working, ...regression.broken }, time);
      judge(await worker.ask("check", target));
    }
  } finally {
    await worker.close();
  }
  result.seconds = Math.round((Date.now() - started) / 1000);
  // A few answers that happened to be late prove nothing.
  const needed = regression.busy ? ROUNDS / 2 : 1;
  result.pass = result.answers >= needed && result.false_clean === 0 && result.missed_codes === 0 && result.false_alarms === 0;
  return result;
}

/** Runs `count` of the tasks at a time and returns their results in order. */
async function inTurns(tasks, count) {
  const results = [];
  let next = 0;
  const work = async () => {
    for (let index; (index = next++) < tasks.length; ) results[index] = await tasks[index]();
  };
  await Promise.all(Array.from({ length: count }, work));
  return results;
}

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "fastlsp-truth-"));
let results = [];
let regressions = [];
let version;
try {
  version = (await exec(BINARY, ["--version"], { cwd: temp, env: process.env })).stdout.trim();
  const names = opt.only.split(",");
  for (const name of names) if (!ECOSYSTEMS[name]) throw new Error(`unknown ecosystem ${name}`);
  const suites = opt.suite.split(",");
  if (suites.includes("cases")) results = (await Promise.all(names.map((name) => runEcosystem(name, temp)))).filter(Boolean);
  if (suites.includes("regressions")) {
    const tasks = REGRESSIONS.filter(({ ecosystem, name }) => names.includes(ecosystem) && name.includes(opt.match)).map((regression, index) => () => runRegression(regression, index, temp));
    regressions = (await inTurns(tasks, WORKERS)).filter(Boolean);
  }
} finally {
  if (RUNTIME) fs.rmSync(RUNTIME, { recursive: true, force: true });
  // Servers may take a moment to let go of their directories.
  try {
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
  } catch (err) {
    console.error(`could not delete ${temp}: ${err.message}`);
  }
}

for (const result of results) {
  console.log(`\n${result.ecosystem} (${version}): ${result.pass ? "PASS" : "FAIL"}`);
  console.log(`  ${result.runs} runs on broken code: ${result.false_clean} false clean, ${result.missed_codes} complete answers without an error the compiler has`);
  console.log(`  ${result.working_runs} runs on working code: ${result.false_alarms} false alarms, ${result.working_not_complete} not complete`);
  console.log(`  ${result.answers_without_status} answers without a consistent status, median ${result.median_ms} ms, p95 ${result.p95_ms} ms`);
  console.log(`  false clean by channel: ${CHANNELS.map((c) => `${c} ${result.by_channel[c].false_clean}/${result.by_channel[c].runs}`).join(", ")}`);
  console.log(`  false clean below a folder named build: ${result.by_folder.build.false_clean}/${result.by_folder.build.runs}, with a hint in the file: ${result.with_hint.false_clean}/${result.with_hint.runs}`);
  for (const row of result.classes) {
    console.log(`    ${row.class.padEnd(40)} runs ${String(row.runs).padStart(3)}  false clean ${String(row.false_clean).padStart(3)}  missed ${String(row.missed_codes).padStart(3)}  complete ${String(row.complete).padStart(3)}  partial, stale or unavailable ${String(row.not_complete).padStart(3)}  median ${row.median_ms} ms`);
  }
}
if (regressions.length) console.log(`\nregressions (${version}): ${regressions.every(({ pass }) => pass) ? "PASS" : "FAIL"}`);
for (const row of regressions) {
  console.log(`  ${row.pass ? "pass" : "FAIL"}  ${`${row.ecosystem}: ${row.regression}`.padEnd(68)} answers ${String(row.answers).padStart(3)}  false clean ${String(row.false_clean).padStart(3)}  missed ${String(row.missed_codes).padStart(3)}  complete ${String(row.complete).padStart(3)}  false alarms ${row.false_alarms}  working code not complete ${row.working_not_complete}  ${row.seconds} s`);
}
if (opt.json) fs.writeFileSync(opt.json, `${JSON.stringify({ version, hardware: hardware(), results, regressions }, null, 2)}\n`);
const outcomes = [...results, ...regressions];
process.exitCode = outcomes.length === 0 ? 2 : outcomes.every(({ pass }) => pass) ? 0 : 1;

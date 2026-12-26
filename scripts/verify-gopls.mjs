#!/usr/bin/env node
// End-to-end check of fastlsp with the real `gopls`, on a small Go module it creates.
//
//   go install golang.org/x/tools/gopls@latest       # and put $(go env GOPATH)/bin on PATH
//   cargo build --release --locked
//   node scripts/verify-gopls.mjs [--bin <fastlsp>] [--runs 31] [--json <file>]
//
// Exit code 0: verified. 1: a check failed. 2: `go` or `gopls` is not installed, nothing was measured.
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { Fastlsp, defaultBinary, fmt, hardware, run, sample, summarize, which } from "./lib.mjs";

const { values: opt } = parseArgs({
  options: {
    bin: { type: "string", default: defaultBinary() },
    runs: { type: "string", default: "31" },
    json: { type: "string" },
  },
});
const RUNS = Number(opt.runs);
if (!Number.isInteger(RUNS) || RUNS < 1) throw new Error("--runs must be a positive integer");

const go = which("go");
const gopls = which("gopls");
if (!go || !gopls) {
  console.error(`SKIPPED: ${[!go && "go", !gopls && "gopls"].filter(Boolean).join(" and ")} not found on PATH. Nothing was measured.`);
  process.exit(2);
}

const FILES = {
  "go.mod": "module example.com/shop\n\ngo 1.21\n",
  "price/price.go": `package price

// Total adds the tax to a net amount in cents.
func Total(net int, taxPercent int) int {
	return net + net*taxPercent/100
}
`,
  "cart/cart.go": `package cart

import "example.com/shop/price"

type Cart struct {
	Items []int
}

func (c *Cart) Sum() int {
	sum := 0
	for _, item := range c.Items {
		sum += price.Total(item, 20)
	}
	return sum
}
`,
  "main.go": `package main

import (
	"fmt"

	"example.com/shop/cart"
	"example.com/shop/price"
)

func main() {
	c := cart.Cart{Items: []int{100, 250}}
	fmt.Println(c.Sum(), price.Total(100, 20))
}
`,
};

const work = fs.mkdtempSync(path.join(os.tmpdir(), "fastlsp-gopls-"));
const repo = path.join(work, "shop");
for (const [name, text] of Object.entries(FILES)) {
  const file = path.join(repo, name);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, text);
}
const fastlsp = new Fastlsp(path.resolve(opt.bin), path.join(work, "stats.json"));
const report = {
  date: new Date().toISOString(),
  fastlsp: fastlsp.version(),
  go: run(go, ["version"]).stdout.trim(),
  gopls: run(gopls, ["version"]).stdout.trim(),
  hardware: hardware(),
  timings: {},
};
let step = "setup";
try {
  fastlsp.stop();

  step = "doctor finds gopls";
  assert.match(fastlsp.call(repo, "doctor").stdout, /\[OK\]\s+gopls\b/);
  console.log(`ok  ${step}`);

  step = "check reports no error in a correct file";
  const cold = fastlsp.untilReady(repo, ["check", "main.go"]);
  assert.match(cold.stdout, /No diagnostics\.\n\[status: complete/);
  report.timings.cold_check = { runs: 1, ms: cold.ms };
  console.log(`ok  ${step}`);

  step = "impact finds both callers in other packages";
  const found = fastlsp.untilReady(repo, ["impact", "price/price.go", "Total"]).stdout;
  assert.match(found, /cart\/cart\.go/);
  assert.match(found, /main\.go/);
  console.log(`ok  ${step}\n${found.trimEnd().replace(/^/gm, "      ")}`);

  step = "outline lists the type and its method";
  const outline = fastlsp.untilReady(repo, ["outline", "cart/cart.go"]).stdout;
  assert.match(outline, /Cart/);
  assert.match(outline, /Sum/);
  console.log(`ok  ${step}\n${outline.trimEnd().replace(/^/gm, "      ")}`);

  for (const [name, args] of Object.entries({
    check: ["check", "main.go"],
    impact: ["impact", "price/price.go", "Total"],
    outline: ["outline", "cart/cart.go"],
  })) {
    sample(3, () => fastlsp.call(repo, ...args));
    report.timings[name] = summarize(sample(RUNS, () => fastlsp.call(repo, ...args)));
  }

  step = "check reports a type error after an edit";
  fs.writeFileSync(path.join(repo, "main.go"), FILES["main.go"].replace("price.Total(100, 20)", 'price.Total("100", 20)'));
  const broken = fastlsp.untilReady(repo, ["check", "main.go"]);
  assert.match(broken.stdout, /cannot use "100"/);
  report.timings.check_after_edit = { runs: 1, ms: broken.ms };
  console.log(`ok  ${step}\n${broken.stdout.trimEnd().replace(/^/gm, "      ")}`);

  step = "check is clean again after the fix";
  fs.writeFileSync(path.join(repo, "main.go"), FILES["main.go"]);
  assert.match(fastlsp.untilReady(repo, ["check", "main.go"]).stdout, /No diagnostics\./);
  console.log(`ok  ${step}`);

  const vet = [go, ["vet", "./..."], { cwd: repo }];
  run(...vet); // fills the build cache
  report.timings["go vet"] = summarize(sample(3, () => run(...vet)));

  console.log(`\n${report.fastlsp}, ${report.go}, ${report.gopls.split("\n")[0]}`);
  for (const [name, t] of Object.entries(report.timings)) {
    console.log(`${name.padEnd(18)} ${t.runs === 1 ? `${fmt(t.ms)} (1 run)` : `${fmt(t.median_ms)} median, ${fmt(t.p95_ms)} p95 (${t.runs} runs)`}`);
  }
  if (opt.json) {
    fs.mkdirSync(path.dirname(path.resolve(opt.json)), { recursive: true });
    fs.writeFileSync(opt.json, `${JSON.stringify(report, null, 2)}\n`);
  }
} catch (error) {
  console.error(`FAILED: ${step}\n${error.message}`);
  process.exitCode = 1;
} finally {
  fastlsp.stop();
  fs.rmSync(work, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}

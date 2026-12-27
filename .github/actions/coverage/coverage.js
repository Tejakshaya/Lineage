// Core logic for the per-test coverage / diff intersection slice.
// Inputs:
//   --coverage <file>  JSON mapping test -> [{file,line}] (or spike format {test:{lines:[{file,line}]}})
//   --diff <file>      unified diff patch (git diff base...head)
//   --base/--head      SHAs to run `git diff base...head` against
//   --out <file>       optional output path
//   --annotations      also print GitHub Check Run annotation directives
// Outputs JSON to stdout: { changed:[{file,line,tests}], uncovered:[{file,line}], byTest:{test:[{file,line}]}, summary }
const fs = require("fs");
const { spawnSync } = require("child_process");

const args = process.argv.slice(2);
const o = {};
for (let i = 0; i < args.length; i++) {
  const a = args[i];
  if (a === "--coverage" || a === "--cov") o.coverage = args[++i];
  else if (a === "--diff") o.diff = args[++i];
  else if (a === "--out") o.out = args[++i];
  else if (a === "--base") o.base = args[++i];
  else if (a === "--head") o.head = args[++i];
  else if (a === "--repo-root") o.repoRoot = args[++i];
  else if (a === "--annotations") o.annotations = true;
  else if (a === "--help") {
    console.log("usage: coverage.js --coverage <json> (--diff <patch> | --base <sha> --head <sha>) [--repo-root <dir>] [--out <file>] [--annotations]");
    process.exit(0);
  }
}
if (!o.coverage || (!o.diff && !(o.base && o.head))) {
  console.error("error: --coverage and (--diff | --base+--head) are required");
  process.exit(2);
}

const repoRootNorm = o.repoRoot ? o.repoRoot.replace(/\\/g, "/").replace(/\/$/, "") : null;
function normFile(f) {
  let p = String(f).replace(/\\/g, "/");
  if (repoRootNorm && p.startsWith(repoRootNorm + "/")) p = p.slice(repoRootNorm.length + 1);
  return p.replace(/^(a|b)\//, "").replace(/^\.\//, "");
}

const tests = new Map();
const raw = JSON.parse(fs.readFileSync(o.coverage, "utf8"));
for (const [t, entries] of Object.entries(raw)) {
  const lines = entries && entries.lines ? entries.lines : entries;
  const set = new Set();
  for (const e of lines || []) {
    const f = normFile(e.file);
    const line = e.line;
    if (f && typeof line === "number") set.add(f + ":" + line);
  }
  tests.set(t, set);
}

let diffText = o.diff ? fs.readFileSync(o.diff, "utf8") : null;
if (!diffText) {
  const git = spawnSync("git", ["diff", `${o.base}...${o.head}`], { encoding: "utf8" });
  if (git.status !== 0) { console.error("git diff failed:", git.stderr); process.exit(1); }
  diffText = git.stdout;
}

const changed = new Map();
const fileOrder = [];
let curFile = null;
let newLine = 0;

function setFile(p) {
  const f = normFile(p);
  if (f && !fileOrder.includes(f)) fileOrder.push(f);
  curFile = f;
  newLine = 0;
  if (!changed.has(f)) changed.set(f, new Map());
}

for (const line of diffText.split("\n")) {
  if (line.startsWith("diff --git ")) {
    const parts = line.slice("diff --git ".length).split(" ");
    const b = parts[parts.length - 1];
    if (b && b.startsWith("b/")) setFile(b.slice(2));
    else if (b) setFile(b);
    continue;
  }
  if (line.startsWith("+++ ")) {
    let p = line.slice(4).replace(/\t.*$/, "").replace(/ .*$/, "");
    if (p && p !== "/dev/null") setFile(p);
    continue;
  }
  const mm = line.match(/^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@/);
  if (mm) {
    newLine = Number(mm[1]);
    if (Number(mm[2] || 0) === 0) newLine = 0;
    continue;
  }
  if (curFile == null) continue;
  if (line.startsWith("+") && !line.startsWith("+++")) {
    const m = changed.get(curFile);
    if (!m.has(newLine)) m.set(newLine, new Set());
    newLine++;
    continue;
  }
  if (line.startsWith(" ") || line.startsWith("\t")) { newLine++; continue; }
  if (line.startsWith("-")) continue;
  if (line === "") { newLine++; continue; }
}

const byTest = new Map();
const changedArr = [];
const uncovered = [];
for (const file of fileOrder) {
  const m = changed.get(file);
  if (!m) continue;
  for (const [line, set] of m.entries()) {
    const covering = [];
    for (const [t, ts] of tests) if (ts.has(file + ":" + line)) covering.push(t);
    changedArr.push({ file, line, tests: covering });
    if (covering.length === 0) uncovered.push({ file, line });
    for (const t of covering) {
      if (!byTest.has(t)) byTest.set(t, []);
      byTest.get(t).push({ file, line });
    }
  }
}
const summary = {
  changedLines: changedArr.length,
  coveredLines: changedArr.filter((x) => x.tests.length > 0).length,
  testedLines: byTest.size,
};
const out = { changed: changedArr, uncovered, byTest: Object.fromEntries(byTest), summary };
const outStr = JSON.stringify(out, null, 2);
if (o.out) fs.writeFileSync(o.out, outStr + "\n");
else process.stdout.write(outStr + "\n");

if (o.annotations) {
  for (const u of uncovered) {
    console.log(`::warning file=${u.file},line=${u.line},title=uncovered line::Changed line not covered by any test`);
  }
  for (const [t, ls] of byTest) {
    for (const { file, line } of ls) {
      console.log(`::notice file=${file},line=${line},title=covered by ${t}::${t} covers this changed line`);
    }
  }
}

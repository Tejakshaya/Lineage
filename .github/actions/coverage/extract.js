// Per-test line+function coverage via llvm-cov, for the spike.
// Usage: node per_test_coverage.js <testbin> <llvmBin> <repoRoot> <outJson> <filterRegex>
const fs = require("fs");
const path = require("path");
const os = require("os");
const { spawnSync } = require("child_process");

const testbin = process.argv[2];
const llvmBin = process.argv[3];
const repoRoot = path.resolve(process.argv[4]);
const outJson = process.argv[5];
const filter = process.argv[6] || ".*";

const ext = process.platform === "win32" ? ".exe" : "";
const LLVM_PROFDATA = path.join(llvmBin, "llvm-profdata" + ext);
const LLVM_COV = path.join(llvmBin, "llvm-cov" + ext);

function run(cmd, args, opts) {
  return spawnSync(cmd, args, Object.assign({ encoding: "buffer", maxBuffer: 256 * 1024 * 1024 }, opts || {}));
}

// test list
const list = run(testbin, ["--list"]).stdout.toString("utf8");
const tests = list
  .split("\n")
  .map((l) => l.replace(/\s*:\s*test\s*$/, "").trim())
  .filter((t) => t && !t.startsWith(":") && new RegExp(filter).test(t));

const work = fs.mkdtempSync(path.join(os.tmpdir(), "ptc_"));
const norm = (p) => p.replace(/\\/g, "/");

function isRepoFile(file) {
  const n = norm(file);
  return n.startsWith(norm(repoRoot)) && n.toLowerCase().endsWith(".rs") && n.includes("/src/");
}

const result = {};
let done = 0;
for (const test of tests) {
  const safe = test.replace(/[^a-zA-Z0-9]/g, "_");
  const profraw = path.join(work, safe + ".profraw");
  const profdata = path.join(work, safe + ".profdata");
  const env = Object.assign({}, process.env, { LLVM_PROFILE_FILE: profraw });
  run(testbin, ["--exact", test, "--test-threads=1"], { env, stdio: "ignore" });
  let entry = { lines: [], functions: [] };
  if (fs.existsSync(profraw)) {
    run(LLVM_PROFDATA, ["merge", "-sparse", profraw, "-o", profdata]);
    if (fs.existsSync(profdata)) {
      const exp = run(LLVM_COV, ["export", testbin, "-instr-profile=" + profdata]);
      if (exp.status === 0) {
        try {
          const d = JSON.parse(exp.stdout.toString("utf8"));
          const files = d.data[0].files || [];
          const topFns = d.data[0].functions || [];
          for (const f of files) {
            if (!isRepoFile(f.filename)) continue;
            const file = norm(f.filename);
            for (const s of f.segments || []) {
              const count = Array.isArray(s) ? s[2] : (s.count || 0);
              const line = Array.isArray(s) ? s[0] : s.line;
              if (count > 0) entry.lines.push({ file, line });
            }
          }
          for (const fn of topFns) {
            if (!fn || (fn.count || 0) <= 0) continue;
            const fnFile = fn.filenames && fn.filenames[0];
            if (!fnFile || !isRepoFile(fnFile)) continue;
            const file = norm(fnFile);
            const regions = fn.regions || [];
            let start = Infinity, end = -Infinity;
            for (const r of regions) {
              const ln = Array.isArray(r) ? r[0] : (r && r.line);
              if (typeof ln === "number") { if (ln < start) start = ln; if (ln > end) end = ln; }
            }
            if (start !== Infinity) entry.functions.push({ name: fn.name, file, start, end });
          }
          // dedupe lines
          const seen = new Set();
          entry.lines = entry.lines.filter((l) => (seen.has(l.file + ":" + l.line) ? false : (seen.add(l.file + ":" + l.line), true)));
        } catch (e) {
          // leave empty
        }
      }
    }
  }
  result[test] = entry;
  done++;
  if (done % 10 === 0 || done === tests.length) {
    process.stderr.write(`[${done}/${tests.length}] ${test}\n`);
  }
  try { fs.unlinkSync(profraw); fs.unlinkSync(profdata); } catch (e) {}
}
fs.writeFileSync(outJson, JSON.stringify(result));
process.stderr.write(`DONE ${done} tests -> ${outJson}\n`);

// Per-test line coverage via llvm-cov (raw Tier 3 harness).
// Usage: node extract.js <testbin> <llvmBin> <repoRoot> <outJson> [filterRegex] [fileExt]
//   fileExt: comma-separated file extensions to include (default: .rs)
const fs = require("fs");
const path = require("path");
const os = require("os");
const { spawnSync } = require("child_process");

const [testbin, llvmBin, repoRoot, outJson, filter = ".*", fileExt = ".rs"] = process.argv.slice(2);
const exts = fileExt.split(",").map((e) => e.trim().toLowerCase());
const ext = process.platform === "win32" ? ".exe" : "";
const PROFDATA = path.join(llvmBin, "llvm-profdata" + ext);
const COV = path.join(llvmBin, "llvm-cov" + ext);
const repo = repoRoot.replace(/\\/g, "/");

const run = (c, a, o) => spawnSync(c, a, { encoding: "buffer", maxBuffer: 256 * 1024 * 1024, ...o });
const work = fs.mkdtempSync(path.join(os.tmpdir(), "ptc_"));
const re = new RegExp(filter);
const result = {};

const list = run(testbin, ["--list"]).stdout.toString("utf8");
const tests = list.split("\n")
  .map((l) => l.replace(/\s*:\s*test\s*$/, "").trim())
  .filter((t) => t && re.test(t));

let i = 0;
for (const test of tests) {
  const safe = test.replace(/[^a-zA-Z0-9]/g, "_");
  const raw = path.join(work, safe + ".profraw");
  const data = path.join(work, safe + ".profdata");
  const env = Object.assign({}, process.env, { LLVM_PROFILE_FILE: raw });
  run(testbin, ["--exact", test, "--test-threads=1"], { env, stdio: "ignore" });
  const lines = [];
  if (fs.existsSync(raw)) {
    run(PROFDATA, ["merge", "-sparse", raw, "-o", data]);
    if (fs.existsSync(data)) {
      const exp = run(COV, ["export", testbin, "-instr-profile=" + data]);
      if (exp.status === 0) {
        try {
          const d = JSON.parse(exp.stdout.toString("utf8"));
          for (const f of (d.data[0] && d.data[0].files) || []) {
            const fp = f.filename.replace(/\\/g, "/");
            if (!fp.startsWith(repo) || !exts.some((e) => fp.toLowerCase().endsWith(e)) || !fp.includes("/src/")) continue;
            const rel = fp.slice(repo.length + 1).replace(/^(a|b)\//, "");
            for (const s of f.segments || []) {
              const arr = Array.isArray(s);
              const count = arr ? s[2] : (s.count || 0);
              const line = arr ? s[0] : s.line;
              if (count > 0 && typeof line === "number") lines.push({ file: rel, line });
            }
          }
        } catch {}
      }
    }
  }
  const seen = new Set();
  result[test] = lines.filter((l) => { const k = l.file + ":" + l.line; if (seen.has(k)) return false; seen.add(k); return true; });
  i++;
  process.stderr.write(`[${i}/${tests.length}] ${test}\n`);
  try { fs.unlinkSync(raw); fs.unlinkSync(data); } catch {}
}
fs.writeFileSync(outJson, JSON.stringify(result));
process.stderr.write(`DONE ${i} tests -> ${outJson}\n`);

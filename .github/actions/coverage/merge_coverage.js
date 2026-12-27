// Merge multiple per-crate extract.js outputs into one normalized coverage JSON.
// Usage: node merge_coverage.js --out <merged.json> <a.json> <b.json> ...
// Test names are prefixed with the input file's stem (e.g. "storage::tests::foo")
// to avoid collisions across crates.
const fs = require("fs");
const path = require("path");
const args = process.argv.slice(2);
let out = null;
const inputs = [];
for (let i = 0; i < args.length; i++) {
  if (args[i] === "--out") out = args[++i];
  else inputs.push(args[i]);
}
if (!out || inputs.length === 0) {
  console.error("usage: merge_coverage.js --out <merged.json> <a.json> <b.json> ...");
  process.exit(2);
}
const merged = {};
for (const inp of inputs) {
  const stem = path.basename(inp, path.extname(inp));
  const data = JSON.parse(fs.readFileSync(inp, "utf8"));
  for (const [k, v] of Object.entries(data)) {
    merged[stem + "::" + k] = v;
  }
}
fs.writeFileSync(out, JSON.stringify(merged));
console.log("merged", inputs.length, "files ->", out, "(", Object.keys(merged).length, "tests )");

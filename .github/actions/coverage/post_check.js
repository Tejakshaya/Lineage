// Create/update a GitHub Check Run with per-test coverage vs diff results.
// Reads inputs from env vars (set by the composite action).
const fs = require("fs");

async function main() {
  const outFile = process.env.INPUT_OUT_FILE;
  const diffHead = process.env.INPUT_DIFF_HEAD;
  const checkRunName = process.env.INPUT_CHECK_RUN_NAME || "Lineage coverage";
  const token = process.env.GITHUB_TOKEN;
  const repo = process.env.GITHUB_REPOSITORY;

  if (!token) throw new Error("GITHUB_TOKEN is not set");
  if (!repo) throw new Error("GITHUB_REPOSITORY is not set");

  const out = JSON.parse(fs.readFileSync(outFile, "utf8"));
  const conclusion = out.summary.changedLines === 0 ? "neutral" : "success";
  const title = `Coverage: ${out.summary.coveredLines}/${out.summary.changedLines} changed lines tested`;
  const uncovered = out.uncovered.length
    ? "Uncovered changed lines:\n" + out.uncovered.map((l) => `- \`${l.file}:${l.line}\``).join("\n")
    : "All changed lines are covered by at least one test.";
  const body = `### Per-test coverage vs diff

\`\`\`json
${JSON.stringify(out.summary, null, 2)}
\`\`\`

${uncovered}
`;

  const headers = {
    Authorization: `Bearer ${token}`,
    Accept: "application/vnd.github+json",
    "Content-Type": "application/json",
  };

  const listResp = await fetch(`https://api.github.com/repos/${repo}/commits/${diffHead}/check-runs`, { headers });
  if (!listResp.ok) throw new Error(`List check runs failed: ${listResp.status}`);
  const listData = await listResp.json();
  const existing = listData.check_runs?.find((r) => r.name === checkRunName);

  const payload = { name: checkRunName, head_sha: diffHead, conclusion, title, body };
  const method = existing ? "PATCH" : "POST";
  const url = existing
    ? `https://api.github.com/repos/${repo}/check-runs/${existing.id}`
    : `https://api.github.com/repos/${repo}/check-runs`;

  const resp = await fetch(url, { method, headers, body: JSON.stringify(payload) });
  if (!resp.ok) {
    const err = await resp.text();
    throw new Error(`Check run API failed: ${resp.status} ${err}`);
  }
  console.log(`${method} check run "${checkRunName}" -> ${resp.status}`);
}

main().catch((e) => {
  console.error(e.message);
  process.exit(1);
});

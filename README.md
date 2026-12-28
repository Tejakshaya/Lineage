# Lineage

> Annotate pull request diffs with the tests that cover each line. Reviewers see the impact and not just the changes

---

## Table of contents

1. [What it is](#what-it-is)
2. [Why](#why)
3. [Architecture](#architecture)
4. [Repository layout](#repository-layout)
5. [Preview](#preview)
6. [Quickstart (local)](#quickstart-local)
7. [Environment variables](#environment-variables)
8. [Database & migrations](#database--migrations)
9. [Running tests / CI](#running-tests--ci)
10. [Docker](#docker)
11. [Roadmap - what's next](#roadmap--whats-next)
12. [Troubleshooting](#troubleshooting)
13. [License](#license)

---

## What it is

Lineage is a Rust workspace that takes a GitHub pull request, correlates the diff against per-test coverage (via `cargo test --no-run` + `llvm-cov export` per test in CI), and emits annotated lines via SSE JSON events and a GitHub Check Run:

- which tests exercise it

Production traffic (request rate and error rate per line) requires custom Prometheus instrumentation emitting file/line labels — virtually no production setup emits these labels (cardinality explosion would melt Prometheus). Without building that pipeline first, production traffic annotations return empty data.

It essententially runs as two services:

- **ingest** — receives GitHub webhooks, queues jobs, fetches coverage, translates base SHA line numbers to head SHA line numbers and stores results in SQLite
- **render** — serves an SSE stream of annotated lines for a given commit SHA

## Why

Personally I think code review today is blind to impact...
A reviewer sees *what* changed but not *what breaks* if it's wrong.
Lineage closes that gap:

- a change touching a line covered by 3 tests gets different scrutiny than a dead branch
- deleted lines that still carry coverage surface as risk before merge (production traffic requires custom Prometheus instrumentation; without it, only coverage is shown)
- rename-only hunks and multi-file diffs are handled correctly, so annotations never silently land on the wrong file
- base SHA keying means coverage/prod data stays consistent even across force-pushes and rebase (webhook passes PR base SHA; worker uses it for diff translation)

## Architecture
<img width="1422" height="1369" alt="760581817-ec4fdd00-ddca-48b2-b0f7-87c8feb6fd24" src="https://github.com/user-attachments/assets/8f903560-4008-4381-9674-3ba9718e343b" />

Invariants:

- a single shared `Arc<Storage>` pool is created once in `main()` (connect + migrate) and reused everywhere — never `Storage::new()` in hot loops
- `should_process(&key, &sha, &base_sha)` gates enqueue; skips only when same `(sha, base_sha)` already processed
- `CoverageEntry.line` / `ProdHit.line` are documented as keyed to **base** commit SHA; `translate_line` converts to head SHA. This contract is not enforced at runtime — if coverage/prod data is keyed to head SHA, translations will be silently wrong.
- SQLite uses WAL + `busy_timeout=5000` for concurrent readers/writers

## Repository layout

```
Lineage/
├── crates/
│   ├── correlator/          # diff parsing + line translation + correlation
│   │   └── src/
│   │       ├── lib.rs       # translate_line, correlate, DiffHunk
│   │       └── parse.rs     # parse_diff, split_diff_git_paths
│   ├── storage/             # SQLite pool, moka cache, migrations
│   │   ├── src/lib.rs       # Storage, LineRecord, insert/get lines
│   │   └── migrations/      # 0001..0006
│   ├── ingest/              # webhook, worker, GitHub client, providers, SSE
│   │   └── src/
│   │       ├── main.rs      # webhook, worker loop, events/metrics, SSE auth
│   │       ├── config.rs    # Config (SecretString, storage, clients)
│   │       ├── github.rs    # RateLimitTracker, installation tokens, check runs
│   │       └── provider.rs  # fetch_prometheus, fetch_codecov
│   └── render/              # SSE endpoint + SSE token auth
│       └── src/main.rs
├── Cargo.toml               # workspace
└── README.md
```

## Preview

Illustrative output (the actual payload is SSE JSON plus a GitHub Check Run with annotations):

```
@@ -42,6 +42,8 @@ fn handle_request(...) {
 42  ctx  fn handle_request(...) {                    [tests: 4]
 43 +new  let validated = validate(input);            [tests: 2]
 44 +new  if !validated { return Err(...); }          [tests: 1]
 45  ctx  process(validated)                          [tests: 4]
```

Reviewers see results via the GitHub Check Run posted on the PR and the `/events` SSE stream. Lineage does not modify the PR diff view itself — annotations appear in the Check Run's "Files changed" tab and via the SSE stream. Production traffic numbers require your own Prometheus instrumentation; otherwise they are empty.

## Quickstart (local)

### 1. Prerequisites

- Rust 1.75+ (`rustup install stable`)
- SQLite 3.35+ (for `ALTER TABLE ... DROP COLUMN` in migration 0006)
- (Optional) A GitHub App (app id + private key) for installation tokens — alternatively set `GITHUB_TOKEN` for zero-config mode
- (Optional) `cargo-watch` for dev

Verify:

```bash
rustc --version        # rustc 1.75.0 or newer
sqlite3 --version      # 3.35.0 or newer
cargo --version
```

### 2. Clone & build

```bash
git clone https://github.com/Tejakshaya/Lineage.git
cd Lineage
cargo build --workspace
cargo test --workspace        # 92 tests
cargo clippy --workspace -- -D warnings
cargo fmt --check
```

### 3. Set up an environment

Create a `.env` (or export) with:

```bash
export DATABASE_URL="sqlite:///tmp/lineage.db?mode=rwc"
export WEBHOOK_SECRET="your-webhook-hmac-secret"   # unset → webhook returns 401
export SSE_TOKEN="your-sse-token"                  # unset → SSE auth skipped
# GitHub auth: EITHER a GitHub App (APP_ID + PRIVATE_KEY + INSTALLATION_ID)
# OR a personal/Actions token for zero-config mode:
export GITHUB_TOKEN="ghp_..."                      # alternative to GitHub App
# export APP_ID="123456"
# export INSTALLATION_ID="123456789"
# export PRIVATE_KEY="$(cat /path/to/app-private-key.pem)"
# Optional production telemetry (Prometheus):
# export PROMETHEUS_URL="http://prometheus:9090"
# export PROMETHEUS_QUERY="sum by (file, line) (rate(http_requests_total[5m]))"  # requires custom file/line labels; virtually no production setup emits these
```

> use a persistent path for `DATABASE_URL` in production (not `/tmp`).

### 4. Run ingest

```bash
cargo run -p ingest
# listens on :3000 by default
# runs migrations on startup, starts worker pool
```

### 5. Run render (separate terminal)

```bash
DATABASE_URL="sqlite:///tmp/lineage.db" SSE_TOKEN="your-sse-token" cargo run -p render
# listens on :3001
```

### 6. Wire the GitHub webhook

In your GitHub App settings, point the webhook URL at:

```
http://<host>:3000/webhook
```

with content type `application/json` and the `WEBHOOK_SECRET` as the secret. Subscribe to `check_suite` events (completed, conclusion=success). Lineage only fires when CI produces a successful check suite. The GitHub App must be installed on the target repo.

### 7. Smoke test

```bash
# health
curl http://localhost:3000/health

# SSE stream for a commit
curl -N -H "Authorization: Bearer $SSE_TOKEN" \
  "http://localhost:3001/events?sha=<commit-sha>"
```

## Environment variables

| Var | Service | Purpose |
|---|---|---|
| `DATABASE_URL` | both | SQLite path (use a persistent volume in prod) |
| `WEBHOOK_SECRET` | ingest | GitHub webhook HMAC secret (unset → 401, no state leak) |
| `SSE_TOKEN` | both | SSE auth token (unset → auth skipped) |
| `PRIVATE_KEY` | ingest | GitHub App private key (stored as zero-on-drop `SecretString`) |
| `APP_ID` | ingest | GitHub App id |
| `INSTALLATION_ID` | ingest | Installation id of the App on the target repo (required, otherwise jobs silently no-op) |
| `PROMETHEUS_URL` | ingest | Prometheus base URL (optional; only works if your metrics emit file/line labels on HTTP requests, which virtually no production setup does) |
| `PROMETHEUS_QUERY` | ingest | PromQL query for line traffic (optional; requires custom file/line label instrumentation) |
| `CODECOV_URL` | ingest | Codecov base URL (optional, legacy — replaced by Tier 3 Action) |
| `CODECOV_TOKEN` | ingest | Codecov API token (optional, legacy — replaced by Tier 3 Action) |
| `INGEST_URL` | ingest | Base URL of the ingest service (used by the GitHub Action to POST coverage JSON; optional) |
| `GITHUB_TOKEN` | ingest | GitHub token for API access (alternative to GitHub App; enables zero-config mode; optional) |
| `RUST_LOG` | ingest | tracing filter (e.g. `info,lineage=debug`) |

## Database & migrations

Migrations live in `crates/storage/migrations/` and they run automatically on `Storage::new()` via sqlx:

| Migration | Purpose |
|---|---|
| `0001_init.sql` | `lines`, `check_runs`, `debounce`, `jobs` |
| `0002_add_jobs_base_sha.sql` | adds `base_sha` to `jobs` |
| `0003_unique_lines.sql` | dedup + unique index on `lines(sha, file, line)` |
| `0004_drop_commits.sql` | removes unused `commits` table |
| `0005_normalize_tests_endpoints.sql` | creates `line_tests`, `line_endpoints` child tables |
| `0006_drop_legacy_columns.sql` | drops `tests`/`endpoints` columns from `lines` |

Schema highlights:

- `lines(sha, file, line, req_per_min, err_rate)` — one row per (sha,file,line)
- `line_tests(sha, file, line, test_name)` — many tests per line
- `line_endpoints(sha, file, line, endpoint)` — many endpoints per line
- `jobs(pr_key, sha, base_sha, repo, pr_number, status, attempts, ...)` — queue
- `debounce(pr_key, sha, base_sha)` — idempotency gate

Querying "which tests cover line X" is now a plain `SELECT test_name FROM line_tests WHERE sha=? AND file=? AND line=?` — no app-side string splitting.

## Running tests / CI

```bash
cargo test --workspace          # 92 tests (45 correlator + 36 ingest + 11 storage)
cargo clippy --workspace -- -D warnings
cargo fmt --check
cargo build --workspace
```

CI pipeline (all must pass):

1. `cargo fmt --check`
2. `cargo clippy --workspace -- -D warnings`
3. `cargo build --workspace`
4. `cargo test --workspace`
5. per-test coverage vs diff (`.github/workflows/coverage.yml`, triggers on PR to `master`) — intersects `llvm-cov` per-test coverage with the PR diff and posts a Check Run with uncovered changed lines. When `INGEST_URL` is set, the Action also POSTs the coverage JSON to the ingest service (`POST /coverage?sha=<sha>`) which stores per-test coverage in SQLite and surfaces it via SSE/Check Run annotations

## Docker

```bash
docker build -t lineage .
docker run -p 3000:3000 -p 3001:3001 \
  -e DATABASE_URL="sqlite:///data/lineage.db?mode=rwc" \
  -e WEBHOOK_SECRET=... -e SSE_TOKEN=... -e APP_ID=... -e INSTALLATION_ID=... -e PRIVATE_KEY=... \
  -v lineage-data:/data lineage
```

Runs both ingest and render in one container (`ingest & render & wait`). Splitting into separate containers + a persistent volume is on the roadmap. 
## Roadmap - what's next

- multi-language support (Go/Python test discovery + coverage tools; Rust-only today)
- AST symbol anchoring fallback for Go/Python (line translation beyond hunks; not implemented)
- split ingest and render into separate containers
- persistent DB volume (move off `/tmp`, fix world-writable)
- broader language support beyond Go/Python
- real diff alignment (Myers) to replace positional replacement heuristic
- integration/e2e tests for worker + webhook + SSE flow (handler-level integration tests exist; full HTTP-level e2e remaining)

## Troubleshooting

- **"database is locked"**  ensure WAL is enabled (automatic in `Storage::new`); check `PRAGMA journal_mode` returns `wal`
- **Webhook returns 401** - `WEBHOOK_SECRET` unset or signature mismatch; both return 401 by design (no state leak)
- **SSE returns 401** - `SSE_TOKEN` set but request missing/wrong `Authorization: Bearer` header
- **Migration fails on `DROP COLUMN`** — need SQLite 3.35+; upgrade or skip migration 0006
- **Clippy `let_unit_value`** - `cache.insert` returns `()`; call without `let _ =`

## License
 MIT

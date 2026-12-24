# Lineage -- Architecture

- ingest (axum/tokio) - webhook reciver, fan out with bounded channels
- storage (SQLite/postgres + moka LRU)- commit SHA keyed and per pod embedded DB
- correlator (rayon)- hunk offset translation, AST anchoring and inverted indexes
- render (SSE + GitHub Check Run API): debounced, batched and rate limited

## event sequence
push → `pull_request.opened` (metadata only) → CI → `check_suite.completed` → ingest → providers → storage → correlator → render → annotated PR

## timing / race handling
- never fetch coverage on `pull_request.opened`.
- trigger annotation only after `check_suite.completed`
- debounce force-pushes
- cache by commit SHA and recompute only changed hunks

## rate limit strategy
- batch GitHub Check Run mutations
- exponential backoff on 429/secondary limits
- per-installation budgeting (5k/hr)

## line number handling
- translate (file, line) through diff hunks
- AST symbol anchoring as fallback

## Ssipped (MVP)
- multi-region, multi-language, non-serialized state and custom profilers
- risk: provider API latency, sampling gaps and SHA drift

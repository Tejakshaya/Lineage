# Lineage 

Annotates every line of pull request diff with two signals
- covering tests -which tests exercise that line
- live production traffic - which endpoints hit that line with request rate and error rate

Reviewers see the blast radius and untested paths inline instead of a raw diff..

## Status of this project:
Experimental/Test Phase, Rust backend. 
First target repo language: Go (or Python)
(MVP scope only - one backend language (Rust), one target repo language (Go or Python), one profiler, one coverage provider. Full multi-language, multi-provider annotation is not yet supported. Expect breaking changes.)

## How it works
- github app receives `check_suite.completed` webhook (CI finished)
- ingest fans out to the coverage provider + profiler + trace backend
- correlator maps each changed line to tests and prod endpoints through diff-hunk offsets + AST symbol anchoring
- render posts a github check run and serves an SSE-annotated diff view 

## Why not existing tools? 
Test Impact Analysis, continuos profiles and trace linkers each cover only one slice, non unifies them into a PR diff view.

# Architecture:

- ingest (axum/tokio) - webhook reciver, fan out with bounded channels
- storage (SQLite/postgres + moka LRU)- commit SHA keyed and per pod embedded DB
- correlator (rayon)- hunk offset translation, AST anchoring and inverted indexes
- render (SSE + GitHub Check Run API): debounced, batched and rate limited

## Event Sequence
push → `pull_request.opened` (metadata only) → CI → `check_suite.completed` → ingest → providers → storage → correlator → render → annotated PR
## Constraints
- never fetch coverage before CI completes
- no shared RocksDB across pods
- debounce force-pushes and respect GitHub 5k/hr + secondary limits

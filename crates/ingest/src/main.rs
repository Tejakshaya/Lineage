pub mod config;
pub mod github;
pub mod provider;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::{get, post},
    Router,
};
use config::Config;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use correlator;

/// Split "owner/repo" into (&owner, repo). Returns None if the value isn't a
/// well-formed "owner/repo" so callers don't hit the GitHub API with empty
/// segments (which fail silently).
pub fn split_repo(repo: &str) -> Option<(String, String)> {
    let (owner, repo_name) = repo.split_once('/')?;
    if owner.is_empty() || repo_name.is_empty() {
        return None;
    }
    Some((owner.to_string(), repo_name.to_string()))
}

/// Human-readable annotation message for one correlated line. Prefers test
/// names, then production endpoints, then notes coverage without test names
/// (Codecov v2 coverage arrays), and finally reports the absence of data.
fn annotation_message(a: &correlator::AnnotatedLine) -> String {
    let deleted_tag = if a.deleted { " [DELETED]" } else { "" };
    let msg = if !a.tests.is_empty() {
        format!("Covered by test(s): {}{}", a.tests.join(", "), deleted_tag)
    } else if !a.endpoints.is_empty() {
        format!(
            "Production traffic on {} (~{} req/min){}",
            a.endpoints.join(", "),
            a.req_per_min.round() as i64,
            deleted_tag
        )
    } else if a.has_coverage {
        format!(
            "Covered (test names unavailable from coverage provider){}",
            deleted_tag
        )
    } else {
        format!(
            "No coverage or production traffic data for this line{}",
            deleted_tag
        )
    };
    if msg.chars().count() > 400 {
        msg.chars().take(400).collect::<String>() + "..."
    } else {
        msg
    }
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct PullRequestRef {
    number: u64,
}

#[derive(Deserialize, Clone)]
struct PullRequestHead {
    sha: String,
}

#[derive(Deserialize)]
struct PullRequest {
    number: u64,
    head: PullRequestHead,
    #[serde(default)]
    base: Option<PullRequestHead>,
}

#[derive(Deserialize)]
struct CheckSuite {
    head_sha: String,
    #[serde(default)]
    pull_requests: Vec<PullRequestRef>,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Payload {
    action: Option<String>,
    repository: Option<Repository>,
    check_suite: Option<CheckSuite>,
    #[serde(default)]
    pull_request: Option<PullRequest>,
}

pub async fn events(
    State(config): State<Config>,
    headers: axum::http::HeaderMap,
    Query(p): Query<EventParams>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let expected = config.sse_token.as_deref().unwrap_or_default();
    let provided = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
        .unwrap_or_default();
    if !expected.is_empty() && provided != expected {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let sha = p.sha.unwrap_or_default();
    let Some(storage) = config.storage.as_ref() else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let storage = storage.clone();

    // Cancellation token: the stream selects on its 2s tick and on this token,
    // and a guard cancels the token when the stream is dropped (client
    // disconnect), so the poll loop stops explicitly instead of running until
    // the next tick.
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_in_loop = cancel.clone();

    let stream = async_stream::stream! {
        let _guard = CancelOnDrop(cancel);
        let mut last_count: usize = 0;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let rows = storage.get_lines(&sha).await.unwrap_or_default();
                    if rows.len() != last_count {
                        for r in &rows {
                            let json = serde_json::json!({"file": r.file, "line": r.line, "tests": r.tests, "endpoints": r.endpoints, "req_per_min": r.req_per_min, "err_rate": r.err_rate});
                            yield Ok(Event::default().data(json.to_string()));
                        }
                        last_count = rows.len();
                    } else {
                        yield Ok(Event::default().comment("keep-alive"));
                    }
                }
                _ = cancel_in_loop.cancelled() => break,
            }
        }
    };

    Ok(Sse::new(stream))
}

/// Cancels the associated token when dropped, so dropping the SSE stream
/// (client disconnect) stops the polling loop explicitly.
struct CancelOnDrop(tokio_util::sync::CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Deserialize)]
struct CoverageChanged {
    file: String,
    line: i64,
    #[serde(default)]
    tests: Vec<String>,
}

#[derive(Deserialize)]
struct CoveragePayload {
    #[serde(default)]
    changed: Vec<CoverageChanged>,
}

/// Accept per-test coverage JSON from the GitHub Action and store it in SQLite.
/// Query param `sha` identifies the commit the coverage applies to.
pub async fn coverage(
    State(config): State<Config>,
    Query(p): Query<CoverageQuery>,
    body: String,
) -> Result<StatusCode, StatusCode> {
    let sha = p.sha.unwrap_or_default();
    if sha.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Some(storage) = config.storage.as_ref() else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let payload: CoveragePayload =
        serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    for c in &payload.changed {
        storage
            .insert_line(&sha, &c.file, c.line, &c.tests, &[], 0.0, 0.0)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
pub struct EventParams {
    sha: Option<String>,
}

#[derive(Deserialize)]
pub struct CoverageQuery {
    sha: Option<String>,
}

#[tracing::instrument(skip(config, headers, body))]
pub async fn webhook(
    State(config): State<Config>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<StatusCode, StatusCode> {
    let secret = config.webhook_secret.as_deref().unwrap_or_default();
    if secret.is_empty() {
        // Treat an unconfigured secret as an authentication failure (not a 500)
        // so unconfigured instances are indistinguishable from configured ones
        // with a wrong signature — avoids leaking configuration state and a DoS
        // vector that lets attackers probe for misconfigured instances.
        return Err(StatusCode::UNAUTHORIZED);
    }
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    mac.update(body.as_bytes());
    let sig_hex = sig.strip_prefix("sha256=").unwrap_or("");
    let sig_bytes = hex::decode(sig_hex).unwrap_or_default();
    if mac.verify_slice(&sig_bytes).is_err() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !config.has_github_credentials() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let parsed: Payload = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let event_type = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // Resolve (sha, pr_numbers) from the event payload. We handle both
    // check_suite completed (CI finished) and pull_request opened/synchronize/
    // reopened (early annotation) so Lineage runs as soon as there is a head
    // SHA to analyze, not only after CI completes.
    let (sha, base_sha, pr_numbers): (String, String, Vec<u64>) = match event_type {
        "check_suite" => {
            if parsed.action.as_deref() != Some("completed") {
                return Ok(StatusCode::OK);
            }
            let cs = match parsed.check_suite {
                Some(cs) => cs,
                None => return Ok(StatusCode::OK),
            };
            if cs.conclusion.as_deref() != Some("success") {
                return Ok(StatusCode::OK);
            }
            (
                cs.head_sha.clone(),
                String::new(),
                cs.pull_requests.iter().map(|p| p.number).collect(),
            )
        }
        "pull_request" => {
            let action = parsed.action.as_deref().unwrap_or("");
            if !matches!(action, "opened" | "synchronize" | "reopened") {
                return Ok(StatusCode::OK);
            }
            let pr = match parsed.pull_request {
                Some(pr) => pr,
                None => return Ok(StatusCode::OK),
            };
            (
                pr.head.sha.clone(),
                pr.base.as_ref().map(|b| b.sha.clone()).unwrap_or_default(),
                vec![pr.number],
            )
        }
        _ => return Ok(StatusCode::OK),
    };
    if sha.is_empty() || pr_numbers.is_empty() {
        return Ok(StatusCode::OK);
    }
    let repo = parsed
        .repository
        .as_ref()
        .map(|r| r.full_name.clone())
        .unwrap_or_default();
    if repo.is_empty() {
        return Ok(StatusCode::OK);
    }
    let storage = config
        .storage
        .as_ref()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    for pr_number in pr_numbers {
        let key = format!("{}/{}", repo, pr_number);
        // Debounce force-pushes and base-SHA drift: skip only when this exact
        // (sha, base_sha) was already processed; otherwise (re)enqueue and
        // record/update the debounce row so stale SHA data is invalidated.
        let should = storage
            .should_process(&key, &sha, &base_sha)
            .await
            .unwrap_or(true);
        if !should {
            continue;
        }
        if let Err(e) = storage
            .enqueue_job(&key, &sha, &base_sha, &repo, pr_number as i64)
            .await
        {
            tracing::error!(error = %e, "failed to enqueue job");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
    Ok(StatusCode::OK)
}

pub async fn metrics(State(config): State<Config>) -> String {
    let mut out = String::new();
    let Some(storage) = config.storage.as_ref() else {
        return out;
    };
    for status in ["pending", "running", "completed", "dead_letter"] {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE status=?")
            .bind(status)
            .fetch_one(&storage.pool)
            .await
            .unwrap_or(0);
        out.push_str(&format!("lineage_jobs_{} {}\n", status, count));
    }
    out
}

/// Build the axum Router with all routes and state. Public for integration tests.
pub fn build_router(config: Config) -> Router {
    Router::new()
        .route("/webhook", post(webhook))
        .route("/events", get(events))
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .route("/coverage", post(coverage))
        .with_state(config)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let mut config = Config::from_env();
    let shared = Arc::new(storage::Storage::new(&config.database_url).await?);
    config.storage = Some(shared.clone());
    // Prune orphaned SHA data older than 100 commits to prevent unbounded growth.
    if let Err(e) = shared.prune_old_shas(100).await {
        tracing::warn!("prune_old_shas failed: {e}");
    }
    let config_for_worker = config.clone();
    let app = Router::new()
        .route("/webhook", post(webhook))
        .route("/events", get(events))
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .route("/coverage", post(coverage))
        .with_state(config);
    let shutdown = Arc::new(AtomicBool::new(false));
    for _ in 0..4 {
        let shutdown_worker = shutdown.clone();
        let config_for_worker = config_for_worker.clone();
        tokio::spawn(async move {
            let storage_opt = &config_for_worker.storage;
            if let Some(storage) = storage_opt.as_ref() {
                let _ = sqlx::query("UPDATE jobs SET status='pending' WHERE status='running'")
                    .execute(&storage.pool)
                    .await;
            }
            loop {
                if shutdown_worker.load(Ordering::Relaxed) {
                    break;
                }
                let storage = match storage_opt.as_ref() {
                    Some(s) => s,
                    None => {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };
                if let Ok(Some((id, _pr_key, sha, base_sha, repo, pr_number))) = sqlx::query_as::<_, (i64, String, String, String, String, i64)>(
                    "SELECT id, pr_key, sha, base_sha, repo, pr_number FROM jobs WHERE status='pending' AND next_run_at <= strftime('%s','now') ORDER BY id LIMIT 1",
                )
                .fetch_optional(&storage.pool)
                .await
                {
                        // claim
                        let claimed = sqlx::query("UPDATE jobs SET status='running', attempts=attempts+1 WHERE id=? AND status='pending'")
                            .bind(id).execute(&storage.pool).await.map(|r| r.rows_affected()).unwrap_or(0);
                        if claimed == 0 {
                            continue;
                        }
                        // process
                        let start = std::time::Instant::now();
                        let result: Result<(), String> = async {
                            if !config_for_worker.has_github_credentials() {
                                return Err("GitHub App credentials not configured".to_string());
                            }
                            let tok = if let Some(gt) = config_for_worker.github_token.as_deref() {
                                gt.to_string()
                            } else {
                                let jwt = github::make_jwt(
                                    config_for_worker.app_id.as_deref().unwrap_or(""),
                                    config_for_worker
                                        .private_key
                                        .as_ref()
                                        .map(|s| s.expose())
                                        .unwrap_or(""),
                                ).map_err(|e| e.to_string())?;
                                let inst: u64 = config_for_worker.installation_id.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0);
                                github::installation_token(
                                    config_for_worker.github_client.as_ref(),
                                    config_for_worker.rate_limit_tracker.as_ref(),
                                    config_for_worker.github_api_base_url.as_str(),
                                    &jwt,
                                    inst,
                                )
                                .await
                                .map_err(|e| e.to_string())?
                            };
                            let (owner, repo_name) = split_repo(&repo).ok_or("invalid repo")?;
                            // Contract: coverage/prod lines are BASE line numbers keyed to the base
                            // commit SHA. Prefer the stored base_sha; fall back to fetching it via
                            // fetch_pr_base_sha so the diff base matches the coverage/prod base.
                            let effective_base = if !base_sha.is_empty() {
                                base_sha.clone()
                            } else {
                                github::fetch_pr_base_sha(
                                    config_for_worker.github_client.as_ref(),
                                    config_for_worker.rate_limit_tracker.as_ref(),
                                    config_for_worker.github_api_base_url.as_str(),
                                    &tok,
                                    &owner,
                                    &repo_name,
                                    pr_number as u64,
                                )
                                .await
                                .unwrap_or_default()
                            };
                            let diff = github::fetch_pr_diff(
                                config_for_worker.github_client.as_ref(),
                                config_for_worker.rate_limit_tracker.as_ref(),
                                config_for_worker.github_api_base_url.as_str(),
                                &tok,
                                &owner,
                                &repo_name,
                                pr_number as u64,
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                            let hunks = correlator::parse_diff(&diff);
                            let prod_hits = if config_for_worker.has_prometheus() {
                                provider::fetch_prometheus(
                                    config_for_worker.github_client.as_ref(),
                                    config_for_worker.rate_limit_tracker.as_ref(),
                                    config_for_worker.prometheus_url.as_deref().unwrap_or(""),
                                        config_for_worker
                                            .prometheus_query
                                            .as_deref()
                                            .unwrap_or(""), // requires custom file/line labels in your metrics
                                )
                                .await
                                .map_err(|e| e.to_string())?
                            } else {
                                vec![]
                            };
                            let cov = if config_for_worker.has_codecov() {
                                provider::fetch_codecov(
                                    config_for_worker.github_client.as_ref(),
                                    config_for_worker.rate_limit_tracker.as_ref(),
                                    config_for_worker.codecov_url.as_deref().unwrap_or(""),
                                    &owner,
                                    &repo_name,
                                    &effective_base,
                                    config_for_worker.codecov_token.as_deref(),
                                )
                                .await
                                .map_err(|e| e.to_string())?
                            } else {
                                vec![]
                            };
                            let annotated = correlator::correlate(&hunks, &cov, &prod_hits);
                            for a in &annotated {
                                storage
                                    .insert_line(
                                        &sha,
                                        &a.file,
                                        a.line as i64,
                                        &a.tests,
                                        &a.endpoints,
                                        a.req_per_min,
                                        a.err_rate,
                                    )
                                    .await
                                    .map_err(|e| format!("insert_line {}:{} : {e}", a.file, a.line))?;
                            }
                            let summary = format!("{} hunks annotated", hunks.len());
                            let messages: Vec<String> = annotated
                                .iter()
                                .take(50)
                                .map(annotation_message)
                                .collect();
                            let anns: Vec<(&str, i64, &str)> = annotated
                                .iter()
                                .take(50)
                                .zip(&messages)
                                .map(|(a, m)| (a.file.as_str(), a.line as i64, m.as_str()))
                                .collect();
                            // Atomically claim check-run creation rights so
                            // multiple ingest instances don't create duplicate
                            // GitHub check runs for the same SHA.
                            let claimed = storage
                                .claim_check_run("Lineage", &sha)
                                .await
                                .map_err(|e| e.to_string())?;
                            if claimed {
                                let rid = github::create_check_run(
                                    config_for_worker.github_client.as_ref(),
                                    config_for_worker.rate_limit_tracker.as_ref(),
                                    config_for_worker.github_api_base_url.as_str(),
                                    &tok,
                                    &owner,
                                    &repo_name,
                                    &sha,
                                    "Lineage",
                                    &summary,
                                    &anns,
                                )
                                .await?;
                                storage
                                    .save_check_run_id("Lineage", &sha, rid)
                                    .await
                                    .map_err(|e| e.to_string())?;
                            } else {
                                // Another instance owns this check run; update
                                // it idempotently if it already has a real id.
                                if let Some(rid) = storage
                                    .get_check_run_id("Lineage", &sha)
                                    .await
                                    .map_err(|e| e.to_string())?
                                {
                                    github::update_check_run(
                                        config_for_worker.github_client.as_ref(),
                                        config_for_worker.rate_limit_tracker.as_ref(),
                                        config_for_worker.github_api_base_url.as_str(),
                                        &tok,
                                        &owner,
                                        &repo_name,
                                        rid,
                                        &summary,
                                        &anns,
                                    )
                                    .await
                                    .map_err(|e| e.to_string())?;
                                }
                            }
                            Ok(())
                        }.await;
                        match result {
                            Ok(_) => {
                                let _ = sqlx::query("UPDATE jobs SET status='completed', error=NULL WHERE id=?").bind(id).execute(&storage.pool).await;
                            }
                            Err(e) => {
                                let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM jobs WHERE id=?").bind(id).fetch_one(&storage.pool).await.unwrap_or(0);
                                if attempts >= 5 {
                                    let _ = sqlx::query("UPDATE jobs SET status='dead_letter', error=? WHERE id=?").bind(&e).bind(id).execute(&storage.pool).await;
                                } else {
                                    let backoff = 2i64.pow(attempts as u32) * 10;
                                    let next = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) + backoff;
                                    let _ = sqlx::query("UPDATE jobs SET status='pending', next_run_at=?, error=? WHERE id=?").bind(next).bind(&e).bind(id).execute(&storage.pool).await;
                                }
                            }
                        }
                        tracing::info!("job {} processed in {:?}", id, start.elapsed());
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
    }

    // Periodic pruning task: remove orphaned SHA data older than 100 commits.
    let prune_storage = shared.clone();
    let prune_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            interval.tick().await;
            if prune_shutdown.load(Ordering::Relaxed) {
                break;
            }
            if let Err(e) = prune_storage.prune_old_shas(100).await {
                tracing::warn!("periodic prune_old_shas failed: {e}");
            }
        }
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], 3000));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let server = axum::serve(listener, app);
    tokio::select! {
        _ = server => {}
        _ = tokio::signal::ctrl_c() => {
            shutdown.store(true, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    fn compute_signature(secret: &str, body: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[tokio::test]
    async fn webhook_missing_secret_returns_401() {
        let config = Config {
            webhook_secret: None,
            ..Config::for_test()
        };
        let headers = HeaderMap::new();
        let result = webhook(State(config), headers, "{}".to_string()).await;
        assert_eq!(result, Err(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test]
    async fn webhook_invalid_signature_returns_401() {
        let config = Config::for_test();
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", "sha256=bad".parse().unwrap());
        let result = webhook(State(config), headers, "{}".to_string()).await;
        assert_eq!(result, Err(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test]
    async fn webhook_valid_signature_not_401() {
        let config = Config::for_test();
        let body = r#"{"action":"opened"}"#;
        let sig = compute_signature("test-webhook-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        let result = webhook(State(config), headers, body.to_string()).await;
        assert_ne!(result, Err(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test]
    async fn webhook_missing_github_credentials_returns_503() {
        let config = Config {
            app_id: None,
            private_key: None,
            installation_id: None,
            github_token: None,
            ..Config::for_test()
        };
        let body = r#"{"action":"completed","repository":{"full_name":"owner/repo"},"check_suite":{"head_sha":"abc123","pull_requests":[{"number":42}],"conclusion":"success"}}"#;
        let sig = compute_signature("test-webhook-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        headers.insert("x-github-event", "check_suite".parse().unwrap());
        let result = webhook(State(config), headers, body.to_string()).await;
        assert_eq!(result, Err(StatusCode::SERVICE_UNAVAILABLE));
    }

    #[test]
    fn annotation_message_prefers_test_names() {
        let a = correlator::AnnotatedLine {
            file: "a.rs".into(),
            line: 1,
            tests: vec!["t1".into()],
            endpoints: vec!["/x".into()],
            req_per_min: 100.0,
            err_rate: 0.0,
            has_coverage: true,
            deleted: false,
        };
        assert_eq!(annotation_message(&a), "Covered by test(s): t1");
    }

    #[test]
    fn annotation_message_uses_endpoints_when_no_tests() {
        let a = correlator::AnnotatedLine {
            file: "a.rs".into(),
            line: 2,
            tests: vec![],
            endpoints: vec!["/x".into(), "/y".into()],
            req_per_min: 12.5,
            err_rate: 0.0,
            has_coverage: false,
            deleted: false,
        };
        assert_eq!(
            annotation_message(&a),
            "Production traffic on /x, /y (~13 req/min)"
        );
    }

    #[test]
    fn annotation_message_notes_coverage_without_test_names() {
        let a = correlator::AnnotatedLine {
            file: "a.rs".into(),
            line: 3,
            tests: vec![],
            endpoints: vec![],
            req_per_min: 0.0,
            err_rate: 0.0,
            has_coverage: true,
            deleted: false,
        };
        assert_eq!(
            annotation_message(&a),
            "Covered (test names unavailable from coverage provider)"
        );
    }

    #[test]
    fn annotation_message_reports_no_data() {
        let a = correlator::AnnotatedLine {
            file: "a.rs".into(),
            line: 4,
            tests: vec![],
            endpoints: vec![],
            req_per_min: 0.0,
            err_rate: 0.0,
            has_coverage: false,
            deleted: false,
        };
        assert_eq!(
            annotation_message(&a),
            "No coverage or production traffic data for this line"
        );
    }

    #[test]
    fn annotation_message_truncates_long_messages() {
        let a = correlator::AnnotatedLine {
            file: "a.rs".into(),
            line: 5,
            tests: vec!["x".repeat(500)],
            endpoints: vec![],
            req_per_min: 0.0,
            err_rate: 0.0,
            has_coverage: true,
            deleted: false,
        };
        let msg = annotation_message(&a);
        assert!(msg.chars().count() <= 403);
        assert!(msg.ends_with("..."));
    }
}

#[cfg(test)]
mod e2e_tests {
    use super::*;
    use axum::http::HeaderMap;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use storage::Storage;
    use tempfile::NamedTempFile;

    fn compute_signature(secret: &str, body: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    async fn test_storage() -> (Arc<Storage>, String) {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let storage = Arc::new(Storage::new(&url).await.unwrap());
        (storage, url)
    }

    #[tokio::test]
    async fn webhook_enqueues_job_e2e() {
        let (storage, _url) = test_storage().await;
        let mut config = Config::for_test();
        config.storage = Some(storage.clone());

        let body = r#"{"action":"completed","repository":{"full_name":"owner/repo"},"check_suite":{"head_sha":"abc123","pull_requests":[{"number":42}],"conclusion":"success"}}"#;
        let sig = compute_signature("test-webhook-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        headers.insert("x-github-event", "check_suite".parse().unwrap());

        let result = webhook(State(config), headers, body.to_string()).await;
        assert_eq!(result, Ok(StatusCode::OK));

        // Job should be enqueued in the DB.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE status='pending'")
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn webhook_idempotent_on_redelivery_e2e() {
        let (storage, _url) = test_storage().await;
        let mut config = Config::for_test();
        config.storage = Some(storage.clone());

        let body = r#"{"action":"completed","repository":{"full_name":"owner/repo"},"check_suite":{"head_sha":"abc123","pull_requests":[{"number":42}],"conclusion":"success"}}"#;
        let sig = compute_signature("test-webhook-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        headers.insert("x-github-event", "check_suite".parse().unwrap());

        // First delivery enqueues the job.
        let result = webhook(State(config.clone()), headers.clone(), body.to_string()).await;
        assert_eq!(result, Ok(StatusCode::OK));

        // Re-delivery of the same (sha, base_sha) should be debounced -> no new job.
        let result = webhook(State(config), headers, body.to_string()).await;
        assert_eq!(result, Ok(StatusCode::OK));

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "duplicate job on re-delivery");
    }

    #[tokio::test]
    async fn insert_and_get_lines_e2e() {
        let (storage, _url) = test_storage().await;
        storage
            .insert_line(
                "abc123",
                "a.rs",
                5,
                &["t1".to_string()],
                &["/api".to_string()],
                10.0,
                0.01,
            )
            .await
            .unwrap();
        let rows = storage.get_lines("abc123").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file, "a.rs");
        assert_eq!(rows[0].line, 5);
        assert_eq!(rows[0].tests, vec!["t1".to_string()]);
        assert_eq!(rows[0].endpoints, vec!["/api".to_string()]);
    }

    #[tokio::test]
    async fn coverage_endpoint_stores_lines_and_tests() {
        let (storage, _url) = test_storage().await;
        let mut config = Config::for_test();
        config.storage = Some(storage.clone());

        let body = r#"{"changed":[{"file":"src/lib.rs","line":5,"tests":["t1","t2"]},{"file":"src/lib.rs","line":6,"tests":[]}]}"#;
        let result = coverage(
            State(config),
            Query(CoverageQuery {
                sha: Some("abc123".to_string()),
            }),
            body.to_string(),
        )
        .await;
        assert_eq!(result, Ok(StatusCode::OK));

        let rows = storage.get_lines("abc123").await.unwrap();
        assert_eq!(rows.len(), 2);
        let r = rows.iter().find(|r| r.line == 5).unwrap();
        assert_eq!(r.tests, vec!["t1".to_string(), "t2".to_string()]);
        let r2 = rows.iter().find(|r| r.line == 6).unwrap();
        assert!(r2.tests.is_empty());
    }
    #[tokio::test]
    async fn full_pipeline_webhook_to_storage_to_sse() {
        // Simulates the full data flow: webhook enqueues a job, worker output
        // (per-test coverage) is stored, and the SSE endpoint can read it back.
        let (storage, _url) = test_storage().await;
        let mut config = Config::for_test();
        config.storage = Some(storage.clone());

        // 1. Webhook enqueues a job for a PR head SHA.
        let body = r#"{"action":"opened","repository":{"full_name":"owner/repo"},"pull_request":{"number":7,"head":{"sha":"prheadsha"}}}"#;
        let sig = compute_signature("test-webhook-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        headers.insert("x-github-event", "pull_request".parse().unwrap());

        let result = webhook(State(config.clone()), headers, body.to_string()).await;
        assert_eq!(result, Ok(StatusCode::OK));

        // Job should be enqueued.
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE pr_key='owner/repo/7' AND sha='prheadsha'",
        )
        .fetch_one(&storage.pool)
        .await
        .unwrap();
        assert_eq!(count, 1);

        // 2. Simulate worker output: POST per-test coverage (as the Action does).
        let cov_body = r#"{"changed":[{"file":"src/lib.rs","line":5,"tests":["t1","t2"]},{"file":"src/lib.rs","line":6,"tests":[]}]}"#;
        let cov_result = coverage(
            State(config),
            Query(CoverageQuery {
                sha: Some("prheadsha".to_string()),
            }),
            cov_body.to_string(),
        )
        .await;
        assert_eq!(cov_result, Ok(StatusCode::OK));

        // 3. Verify SSE data source (storage) has the lines.
        let rows = storage.get_lines("prheadsha").await.unwrap();
        assert_eq!(rows.len(), 2);
        let r = rows.iter().find(|r| r.line == 5).unwrap();
        assert_eq!(r.tests, vec!["t1".to_string(), "t2".to_string()]);
    }

    #[tokio::test]
    async fn pull_request_opened_enqueues_job_e2e() {
        let (storage, _url) = test_storage().await;
        let mut config = Config::for_test();
        config.storage = Some(storage.clone());

        let body = r#"{"action":"opened","repository":{"full_name":"owner/repo"},"pull_request":{"number":7,"head":{"sha":"prheadsha"}}}"#;
        let sig = compute_signature("test-webhook-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        headers.insert("x-github-event", "pull_request".parse().unwrap());

        let result = webhook(State(config), headers, body.to_string()).await;
        assert_eq!(result, Ok(StatusCode::OK));

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE pr_key='owner/repo/7' AND sha='prheadsha'",
        )
        .fetch_one(&storage.pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "pull_request opened should enqueue a job");
    }
}

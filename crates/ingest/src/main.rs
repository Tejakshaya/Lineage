mod config;
mod github;
mod provider;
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
use sqlx::SqlitePool;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex as TokioMutex;

static CHECK_RUN_LOCK: TokioMutex<()> = TokioMutex::const_new(());

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct PullRequestRef {
    number: u64,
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
struct Installation {
    id: u64,
}

#[derive(Deserialize)]
struct Payload {
    action: Option<String>,
    repository: Option<Repository>,
    check_suite: Option<CheckSuite>,
    installation: Option<Installation>,
}

async fn events(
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
        .or_else(|| p.token.clone())
        .unwrap_or_default();
    if expected.is_empty() || provided != expected {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let db = config.database_url.clone();
    let sha = p.sha.unwrap_or_default();

    let stream = async_stream::stream! {
        let pool = SqlitePool::connect(&db).await.ok();
        let mut last_count: usize = 0;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            interval.tick().await;
            if let Some(pool) = &pool {
                let rows = sqlx::query_as::<_, (String, i64, String, String, f64, f64)>(
                    "SELECT file, line, tests, endpoints, req_per_min, err_rate FROM lines WHERE sha = ?",
                )
                .bind(&sha)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
                if rows.len() != last_count {
                    for r in &rows {
                        let json = serde_json::json!({"file": r.0, "line": r.1, "tests": r.2, "endpoints": r.3, "req_per_min": r.4, "err_rate": r.5});
                        yield Ok(Event::default().data(json.to_string()));
                    }
                    last_count = rows.len();
                } else {
                    yield Ok(Event::default().comment("keep-alive"));
                }
            } else {
                yield Ok(Event::default().comment("keep-alive"));
            }
        }
    };

    Ok(Sse::new(stream))
}

#[derive(Deserialize)]
struct EventParams {
    sha: Option<String>,
    token: Option<String>,
}

#[tracing::instrument(skip(config, headers, body))]
async fn webhook(
    State(config): State<Config>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<StatusCode, StatusCode> {
    let secret = config.webhook_secret.as_deref().unwrap_or_default();
    if secret.is_empty() {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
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
    let parsed: Payload = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let event_type = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if event_type != "check_suite" {
        return Ok(StatusCode::OK);
    }
    if parsed.action.as_deref() != Some("completed") {
        return Ok(StatusCode::OK);
    }
    let check_suite = match parsed.check_suite {
        Some(cs) => cs,
        None => return Ok(StatusCode::OK),
    };
    if check_suite.conclusion.as_deref() != Some("success") {
        return Ok(StatusCode::OK);
    }
    let sha = check_suite.head_sha.clone();
    if sha.is_empty() {
        return Ok(StatusCode::OK);
    }
    let repo = parsed
        .repository
        .as_ref()
        .map(|r| r.full_name.clone())
        .unwrap_or_default();
    let pr_numbers: Vec<u64> = check_suite
        .pull_requests
        .iter()
        .map(|pr| pr.number)
        .collect();
    if pr_numbers.is_empty() {
        return Ok(StatusCode::OK);
    }
    let payload_installation = parsed.installation.as_ref().map(|i| i.id);
    let s0 = storage::Storage::new(&config.database_url)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    for pr_number in pr_numbers {
        let key = format!("{}/{}", repo, pr_number);
        let _ = s0.enqueue_job(&key, &sha, &repo, pr_number as i64).await;
    }
    Ok(StatusCode::OK)
}

async fn metrics(State(config): State<Config>) -> String {
    let mut out = String::new();
    if let Ok(st) = storage::Storage::new(&config.database_url).await {
        for status in ["pending", "running", "completed", "dead_letter"] {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE status=?")
                .bind(status)
                .fetch_one(&st.pool)
                .await
                .unwrap_or(0);
            out.push_str(&format!("lineage_jobs_{} {}\n", status, count));
        }
    }
    out
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let config = Config::from_env();
    let config_for_worker = config.clone();
    let app = Router::new()
        .route("/webhook", post(webhook))
        .route("/events", get(events))
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .with_state(config);
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_worker = shutdown.clone();
    for _ in 0..4 {
        let shutdown_worker = shutdown.clone();
        let config_for_worker = config_for_worker.clone();
        tokio::spawn(async move {
            if let Ok(st) = storage::Storage::new(&config_for_worker.database_url).await {
                let _ = sqlx::query("UPDATE jobs SET status='pending' WHERE status='running'")
                    .execute(&st.pool).await;
            }
            loop {
            if shutdown_worker.load(Ordering::Relaxed) { break; }
            if let Ok(st) = storage::Storage::new(&config_for_worker.database_url).await {
                if let Ok(row) = sqlx::query_as::<_, (i64, String, String, String, i64)>(
                    "SELECT id, pr_key, sha, repo, pr_number FROM jobs WHERE status='pending' AND next_run_at <= strftime('%s','now') ORDER BY id LIMIT 1",
                )
                .fetch_optional(&st.pool)
                .await
                {
                    if let Some((id, pr_key, sha, repo, pr_number)) = row {
                        // claim
                        let claimed = sqlx::query("UPDATE jobs SET status='running', attempts=attempts+1 WHERE id=? AND status='pending'")
                            .bind(id).execute(&st.pool).await.map(|r| r.rows_affected()).unwrap_or(0);
                        if claimed == 0 {
                            continue;
                        }
                        // process
                        let start = std::time::Instant::now();
                        let result: Result<(), String> = async {
                            if !config_for_worker.has_github_credentials() { return Ok(()); }
                            let jwt = github::make_jwt(
                                config_for_worker.app_id.as_deref().unwrap_or(""),
                                config_for_worker.private_key.as_deref().unwrap_or(""),
                            ).map_err(|e| e.to_string())?;
                            let inst: u64 = config_for_worker.installation_id.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0);
                            let tok = github::installation_token(&jwt, inst).await.map_err(|e| e.to_string())?;
                            let diff = github::fetch_pr_diff(&tok, repo.split('/').next().unwrap_or(""), repo.split('/').nth(1).unwrap_or(""), pr_number as u64).await.map_err(|e| e.to_string())?;
                            let hunks = correlator::parse_diff(&diff);
                            let prod_hits = if config_for_worker.has_prometheus() {
                                provider::fetch_prometheus(config_for_worker.prometheus_url.as_deref().unwrap_or(""), config_for_worker.prometheus_query.as_deref().unwrap_or("sum by (file, line) (rate(http_requests_total[5m]))")).await
                            } else { vec![] };
                            let cov = if config_for_worker.has_codecov() {
                                provider::fetch_codecov(config_for_worker.codecov_url.as_deref().unwrap_or(""), repo.split('/').next().unwrap_or(""), repo.split('/').nth(1).unwrap_or(""), &sha, config_for_worker.codecov_token.as_deref()).await
                            } else { vec![] };
                            let annotated = correlator::correlate(&hunks, &cov, &prod_hits);
                            if let Ok(s) = storage::Storage::new(&config_for_worker.database_url).await {
                                for a in &annotated {
                                    let _ = s.insert_line(&sha, &a.file, a.line as i64, &a.tests.join(","), &a.endpoints.join(","), a.req_per_min, a.err_rate).await;
                                }
                            }
                            let owner = repo.split('/').next().unwrap_or("");
                            let repo_name = repo.split('/').nth(1).unwrap_or("");
                            let summary = format!("{} hunks annotated", hunks.len());
                            let s = storage::Storage::new(&config_for_worker.database_url).await.ok();
                            let anns: Vec<(&str, i64, &str)> = annotated.iter().take(50).map(|a| (a.file.as_str(), a.line as i64, "Lineage")).collect();
                            let _guard = CHECK_RUN_LOCK.lock().await;
                            if let Some(st) = s.as_ref() {
                                if let Ok(Some(rid)) = st.get_check_run_id("Lineage", &sha).await {
                                    let _ = github::update_check_run(&tok, owner, repo_name, rid, &summary).await;
                                } else if let Ok(Some(rid)) = github::create_check_run(&tok, owner, repo_name, &sha, "Lineage", &summary, &anns).await {
                                    let _ = st.save_check_run_id("Lineage", &sha, rid).await;
                                }
                            } else {
                                let _ = github::create_check_run(&tok, owner, repo_name, &sha, "Lineage", &summary, &anns).await;
                            }
                            Ok(())
                        }.await;
                        match result {
                            Ok(_) => {
                                let _ = sqlx::query("UPDATE jobs SET status='completed', error=NULL WHERE id=?").bind(id).execute(&st.pool).await;
                            }
                            Err(e) => {
                                let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM jobs WHERE id=?").bind(id).fetch_one(&st.pool).await.unwrap_or(0);
                                if attempts >= 5 {
                                    let _ = sqlx::query("UPDATE jobs SET status='dead_letter', error=? WHERE id=?").bind(&e).bind(id).execute(&st.pool).await;
                                } else {
                                    let backoff = 2i64.pow(attempts as u32) * 10;
                                    let next = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) + backoff;
                                    let _ = sqlx::query("UPDATE jobs SET status='pending', next_run_at=?, error=? WHERE id=?").bind(next).bind(&e).bind(id).execute(&st.pool).await;
                                }
                            }
                        }
                        tracing::info!("job {} processed in {:?}", id, start.elapsed());
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}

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
    async fn webhook_missing_secret_returns_500() {
        let config = Config {
            webhook_secret: None,
            ..Config::for_test()
        };
        let headers = HeaderMap::new();
        let result = webhook(State(config), headers, "{}".to_string()).await;
        assert_eq!(result, Err(StatusCode::INTERNAL_SERVER_ERROR));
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
}

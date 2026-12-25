mod github;
mod provider;
use axum::{
    extract::Query,
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::{get, post},
    Router,
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use sqlx::SqlitePool;
use std::convert::Infallible;
use std::net::SocketAddr;

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}
#[derive(Deserialize)]
struct Head {
    sha: String,
}
#[derive(Deserialize)]
struct PullRequest {
    number: u64,
    head: Option<Head>,
}
#[derive(Deserialize)]
struct EventParams {
    sha: Option<String>,
    db: Option<String>,
    token: Option<String>,
}

async fn events(
    Query(p): Query<EventParams>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let expected = std::env::var("SSE_TOKEN").unwrap_or_default();
    if expected.is_empty() || p.token.as_deref() != Some(&expected) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let db = p.db.unwrap_or_else(|| {
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:///tmp/lineage.db".into())
    });
    let sha = p.sha.unwrap_or_default();
    let rows = if let Ok(pool) = SqlitePool::connect(&db).await {
        sqlx::query_as::<_, (String, i64, String, String, f64, f64)>(
            "SELECT file, line, tests, endpoints, req_per_min, err_rate FROM lines WHERE sha = ?",
        )
        .bind(&sha)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
    } else {
        vec![]
    };
    let events: Vec<Result<Event, Infallible>> = rows.into_iter().map(|r| {
        let json = serde_json::json!({"file": r.0, "line": r.1, "tests": r.2, "endpoints": r.3, "req_per_min": r.4, "err_rate": r.5});
        Ok(Event::default().data(json.to_string()))
    }).collect();
    Ok(Sse::new(futures::stream::iter(events)))
}
#[derive(Deserialize)]
struct Payload {
    action: Option<String>,
    repository: Option<Repository>,
    pull_request: Option<PullRequest>,
}

async fn webhook(headers: axum::http::HeaderMap, body: String) -> Result<StatusCode, StatusCode> {
    let secret = std::env::var("WEBHOOK_SECRET").unwrap_or_default();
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
    let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    if expected != sig {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let parsed: Payload = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let _ = parsed.action;
    let sha = parsed
        .pull_request
        .as_ref()
        .and_then(|p| p.head.as_ref())
        .map(|h| h.sha.clone())
        .unwrap_or_default();
    let repo = parsed
        .repository
        .as_ref()
        .map(|r| r.full_name.clone())
        .unwrap_or_default();
    let key = format!(
        "{}/{}",
        repo,
        parsed.pull_request.as_ref().map(|p| p.number).unwrap_or(0)
    );
    let db_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:///tmp/lineage.db?mode=rwc".into());
    let s0 = storage::Storage::new(&db_url)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !s0
        .should_process(&key, &sha)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Ok(StatusCode::OK);
    }
    if let (Ok(app_id), Ok(pem), Ok(inst)) = (
        std::env::var("APP_ID"),
        std::env::var("PRIVATE_KEY"),
        std::env::var("INSTALLATION_ID"),
    ) {
        if let Ok(jwt) = github::make_jwt(&app_id, &pem) {
            let inst: u64 = inst.parse().unwrap_or(0);
            let pr = parsed.pull_request.map(|p| p.number).unwrap_or(0);
            tokio::spawn(async move {
                if let Ok(tok) = github::installation_token(&jwt, inst).await {
                    if let Ok(diff) = github::fetch_pr_diff(
                        &tok,
                        repo.split('/').next().unwrap_or(""),
                        repo.split('/').nth(1).unwrap_or(""),
                        pr,
                    )
                    .await
                    {
                        let hunks = correlator::parse_diff(&diff);
                        let db_url = std::env::var("DATABASE_URL")
                            .unwrap_or_else(|_| "sqlite:///tmp/lineage.db?mode=rwc".into());
                        let prod_hits = if let Ok(prom) = std::env::var("PROMETHEUS_URL") {
                            provider::fetch_prometheus(&prom, "up").await
                        } else {
                            vec![]
                        };
                        let cov = if let Ok(url) = std::env::var("CODECOV_URL") {
                            provider::fetch_codecov(&url).await
                        } else {
                            vec![]
                        };
                        let annotated = correlator::correlate(&hunks, &cov, &prod_hits);
                        if let Ok(s) = storage::Storage::new(&db_url).await {
                            for a in &annotated {
                                let _ = s
                                    .insert_line(
                                        &sha,
                                        &a.file,
                                        a.line as i64,
                                        &a.tests.join(","),
                                        &a.endpoints.join(","),
                                        a.req_per_min,
                                        a.err_rate,
                                    )
                                    .await;
                            }
                        }
                        let owner = repo.split('/').next().unwrap_or("");
                        let repo_name = repo.split('/').nth(1).unwrap_or("");
                        let summary = format!("{} hunks annotated", hunks.len());
                        let s = storage::Storage::new(&db_url).await.ok();
                        let anns: Vec<(&str, i64, &str)> = annotated
                            .iter()
                            .take(50)
                            .map(|a| (a.file.as_str(), a.line as i64, "Lineage"))
                            .collect();
                        if let Some(st) = s.as_ref() {
                            if let Ok(Some(rid)) = st.get_check_run_id("Lineage", &sha).await {
                                let _ =
                                    github::update_check_run(&tok, owner, repo_name, rid, &summary)
                                        .await;
                            } else if let Ok(Some(rid)) = github::create_check_run(
                                &tok, owner, repo_name, &sha, "Lineage", &summary, &anns,
                            )
                            .await
                            {
                                let _ = st.save_check_run_id("Lineage", &sha, rid).await;
                            }
                        } else {
                            let _ = github::create_check_run(
                                &tok, owner, repo_name, &sha, "Lineage", &summary, &anns,
                            )
                            .await;
                        }
                    }
                }
            });
        }
    }
    Ok(StatusCode::OK)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let app = Router::new()
        .route("/webhook", post(webhook))
        .route("/events", get(events))
        .route("/health", get(|| async { "ok" }));
    let addr = SocketAddr::from(([0, 0, 0, 0], 3000));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn compute_signature(secret: &str, body: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[tokio::test]
    async fn webhook_missing_secret_returns_500() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::remove_var("WEBHOOK_SECRET");
        let headers = HeaderMap::new();
        let result = webhook(headers, "{}".to_string()).await;
        assert_eq!(result, Err(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[tokio::test]
    async fn webhook_invalid_signature_returns_401() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("WEBHOOK_SECRET", "test-secret");
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", "sha256=bad".parse().unwrap());
        let result = webhook(headers, "{}".to_string()).await;
        assert_eq!(result, Err(StatusCode::UNAUTHORIZED));
        std::env::remove_var("WEBHOOK_SECRET");
    }

    #[tokio::test]
    async fn webhook_valid_signature_not_401() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("WEBHOOK_SECRET", "test-secret");
        let body = r#"{"action":"opened"}"#;
        let sig = compute_signature("test-secret", body);
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", sig.parse().unwrap());
        let result = webhook(headers, body.to_string()).await;
        assert_ne!(result, Err(StatusCode::UNAUTHORIZED));
        std::env::remove_var("WEBHOOK_SECRET");
    }
}

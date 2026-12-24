mod github;
use axum::{http::StatusCode, routing::post, Router};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::net::SocketAddr;

#[derive(Deserialize)]
struct Repository { full_name: String }
#[derive(Deserialize)]
struct Head { sha: String }
#[derive(Deserialize)]
struct PullRequest { number: u64, head: Option<Head> }
#[derive(Deserialize)]
struct Payload {
    action: Option<String>,
    repository: Option<Repository>,
    pull_request: Option<PullRequest>,
}

async fn webhook(
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<StatusCode, StatusCode> {
    let secret = std::env::var("WEBHOOK_SECRET").unwrap_or_default();
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    mac.update(body.as_bytes());
    let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    if expected != sig {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let parsed: Payload = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let _ = parsed.action;
    if let (Ok(app_id), Ok(pem), Ok(inst)) = (std::env::var("APP_ID"), std::env::var("PRIVATE_KEY"), std::env::var("INSTALLATION_ID")) {
        if let Ok(jwt) = github::make_jwt(&app_id, &pem) {
            let inst: u64 = inst.parse().unwrap_or(0);
            let sha = parsed.pull_request.as_ref().and_then(|p| p.head.as_ref()).map(|h| h.sha.clone()).unwrap_or_default();
            let repo = parsed.repository.map(|r| r.full_name).unwrap_or_default();
            let pr = parsed.pull_request.map(|p| p.number).unwrap_or(0);
            tokio::spawn(async move {
                if let Ok(tok) = github::installation_token(&jwt, inst).await {
                    if let Ok(diff) = github::fetch_pr_diff(&tok, repo.split('/').next().unwrap_or(""), repo.split('/').nth(1).unwrap_or(""), pr).await {
                        let hunks = correlator::parse_diff(&diff);
                        let db_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:///tmp/lineage.db?mode=rwc".into());
                        if let Ok(s) = storage::Storage::new(&db_url).await {
                            for h in &hunks {
                                for l in h.new_start..(h.new_start + h.new_count) {
                                    let _ = s.insert_line(&sha, &h.file, l as i64, "", "", 0.0, 0.0).await;
                                }
                            }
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
    let app = Router::new().route("/webhook", post(webhook));
    let addr = SocketAddr::from(([0, 0, 0, 0], 3000));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

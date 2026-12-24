mod github;
use axum::{http::StatusCode, routing::post, Router};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::net::SocketAddr;

#[derive(Deserialize)]
struct Payload {
    action: Option<String>,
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
            tokio::spawn(async move { let _ = github::installation_token(&jwt, inst).await; });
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

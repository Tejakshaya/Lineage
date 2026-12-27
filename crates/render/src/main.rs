use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::get,
    Router,
};
use serde::Deserialize;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use storage::Storage;

#[derive(Deserialize)]
struct Params {
    sha: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let db = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:///tmp/lineage.db".into());
    let shared = Arc::new(Storage::new(&db).await?);
    let app = Router::new()
        .route("/events", get(handler))
        .with_state(shared.clone());
    let addr = SocketAddr::from(([0, 0, 0, 0], 3001));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn handler(
    State(storage): State<Arc<Storage>>,
    headers: axum::http::HeaderMap,
    Query(p): Query<Params>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let expected = std::env::var("SSE_TOKEN").unwrap_or_default();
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

    let stream = async_stream::stream! {
        let mut last_count: usize = 0;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            interval.tick().await;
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
    };

    Ok(Sse::new(stream))
}

#[cfg(test)]
mod tests {}

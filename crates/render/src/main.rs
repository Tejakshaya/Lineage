use axum::{
    extract::Query,
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::get,
    Router,
};
use serde::Deserialize;
use std::convert::Infallible;
use std::net::SocketAddr;
use storage::Storage;

#[derive(Deserialize)]
struct Params {
    sha: Option<String>,
    token: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = Router::new().route("/events", get(handler));
    let addr = SocketAddr::from(([0, 0, 0, 0], 3001));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn handler(
    headers: axum::http::HeaderMap,
    Query(p): Query<Params>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let expected = std::env::var("SSE_TOKEN").unwrap_or_default();
    let provided = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
        .or(p.token.clone())
        .unwrap_or_default();
    if expected.is_empty() || provided != expected {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let sha = p.sha.unwrap_or_default();
    let db = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:///tmp/lineage.db".into());

    let stream = async_stream::stream! {
        let storage = Storage::new(&db).await.ok();
        let mut last_count: usize = 0;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            interval.tick().await;
            if let Some(storage) = &storage {
                let rows = storage.get_lines(&sha).await.unwrap_or_default();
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

#[cfg(test)]
mod tests {}

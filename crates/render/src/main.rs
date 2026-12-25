use axum::{
    extract::Query,
    response::sse::{Event, Sse},
    routing::get,
    Router,
};
use futures::stream;
use serde::Deserialize;
use sqlx::SqlitePool;
use std::convert::Infallible;
use std::net::SocketAddr;

#[derive(Deserialize)]
struct Params {
    sha: Option<String>,
    db: Option<String>,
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
    Query(p): Query<Params>,
) -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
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
    let events: Vec<Result<Event, Infallible>> = rows
        .into_iter()
        .map(|r| {
            let json = serde_json::json!({
                "file": r.0, "line": r.1, "tests": r.2, "endpoints": r.3,
                "req_per_min": r.4, "err_rate": r.5
            });
            Ok(Event::default().data(json.to_string()))
        })
        .collect();
    Sse::new(stream::iter(events))
}

use axum::{
    extract::Query,
    http::StatusCode,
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

async fn fetch_lines(params: Params) -> Vec<Result<Event, Infallible>> {
    let db = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:///tmp/lineage.db".into());
    let sha = params.sha.unwrap_or_default();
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
    rows.into_iter()
        .map(|r| {
            let json = serde_json::json!({
                "file": r.0, "line": r.1, "tests": r.2, "endpoints": r.3,
                "req_per_min": r.4, "err_rate": r.5
            });
            Ok(Event::default().data(json.to_string()))
        })
        .collect()
}

async fn handler(
    Query(p): Query<Params>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let expected = std::env::var("SSE_TOKEN").unwrap_or_default();
    if expected.is_empty() || p.token.as_deref() != Some(&expected) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let sha = p.sha.unwrap_or_default();
    let db = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:///tmp/lineage.db".into());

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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;
    use tempfile::NamedTempFile;

    async fn setup_db() -> (NamedTempFile, String) {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS lines (id INTEGER PRIMARY KEY AUTOINCREMENT, sha TEXT NOT NULL, file TEXT NOT NULL, line INTEGER NOT NULL, tests TEXT NOT NULL, endpoints TEXT NOT NULL, req_per_min REAL NOT NULL, err_rate REAL NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        (f, url)
    }

    #[tokio::test]
    async fn fetch_lines_returns_stored_lines() {
        let (_file, url) = setup_db().await;
        std::env::set_var("DATABASE_URL", &url);
        let pool = SqlitePool::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO lines (sha, file, line, tests, endpoints, req_per_min, err_rate) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind("abc")
            .bind("a.rs")
            .bind(5i64)
            .bind("t1")
            .bind("/api")
            .bind(10.0)
            .bind(0.01)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let params = Params {
            sha: Some("abc".into()),
            token: None,
        };
        let events = fetch_lines(params).await;
        assert_eq!(events.len(), 1);
        assert!(events[0].is_ok());
    }

    #[tokio::test]
    async fn fetch_lines_returns_empty_for_unknown_sha() {
        let (_file, url) = setup_db().await;
        std::env::set_var("DATABASE_URL", &url);
        let params = Params {
            sha: Some("nonexistent".into()),
            token: None,
        };
        let events = fetch_lines(params).await;
        assert!(events.is_empty());
    }
}

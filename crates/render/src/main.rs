use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::get,
    Router,
};
use serde::Deserialize;
use std::collections::hash_map::DefaultHasher;
use std::convert::Infallible;
use std::hash::Hasher;
use std::net::SocketAddr;
use std::sync::Arc;
use storage::Storage;

#[derive(Deserialize)]
struct Params {
    sha: Option<String>,
}

struct AppState {
    storage: Arc<Storage>,
    sse_token: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let db = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:///tmp/lineage.db?mode=rwc".into());
    let sse_token = std::env::var("SSE_TOKEN").ok();
    let shared = Arc::new(Storage::new(&db).await?);
    let state = Arc::new(AppState {
        storage: shared,
        sse_token,
    });
    let app = Router::new()
        .route("/events", get(handler))
        .route("/health", get(|| async { "ok" }))
        .with_state(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], 3001));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(p): Query<Params>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let expected = state.sse_token.as_deref().unwrap_or_default();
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
    let storage = state.storage.clone();

    // Cancellation token: the stream selects on its 2s tick and on this token,
    // and a guard cancels the token when the stream is dropped (client
    // disconnect), so the poll loop stops explicitly instead of running until
    // the next tick.
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_in_loop = cancel.clone();

    let stream = async_stream::stream! {
        let _guard = CancelOnDrop(cancel);
        // Tracks (file, line) -> content hash so we only (re)send when data
        // actually changes, and cap the map to prevent unbounded growth on
        // long-lived SSE connections.
        const SENT_CAP: usize = 10_000;
        let mut sent: std::collections::HashMap<(String, i64), u64> =
            std::collections::HashMap::with_capacity(SENT_CAP);
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let rows = storage.get_lines(&sha).await.unwrap_or_default();
                    let mut new_count = 0;
                    for r in &rows {
                        let key = (r.file.clone(), r.line);
                        let mut h = DefaultHasher::new();
                        h.write(r.file.as_bytes());
                        h.write_i64(r.line);
                        for t in &r.tests { h.write(t.as_bytes()); }
                        for e in &r.endpoints { h.write(e.as_bytes()); }
                        h.write_u64(r.req_per_min.to_bits());
                        h.write_u64(r.err_rate.to_bits());
                        let content_hash = h.finish();
                        match sent.get(&key) {
                            Some(prev) if *prev == content_hash => {}
                            _ => {
                                let json = serde_json::json!({"file": r.file, "line": r.line, "tests": r.tests, "endpoints": r.endpoints, "req_per_min": r.req_per_min, "err_rate": r.err_rate});
                                yield Ok(Event::default().data(json.to_string()));
                                sent.insert(key, content_hash);
                                new_count += 1;
                                // Evict oldest entries when over cap.
                                if sent.len() > SENT_CAP {
                                    if let Some(k) = sent.keys().next().cloned() {
                                        sent.remove(&k);
                                    }
                                }
                            }
                        }
                    }
                    if new_count == 0 {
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

#[cfg(test)]
mod tests {}

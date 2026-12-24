use axum::{routing::get, Router, response::sse::{Event, Sse}};
use futures::stream;
use std::convert::Infallible;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = Router::new().route("/events", get(|| async {
        let s = stream::iter(vec![Ok::<_, Infallible>(Event::default().data("ok"))]);
        Sse::new(s)
    }));
    let addr = SocketAddr::from(([0, 0, 0, 0], 3001));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

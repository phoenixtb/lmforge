//! Stopping the API while clients are connected.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use axum::response::sse::{Event, Sse};
use axum::{Router, routing::get};
use futures::{StreamExt, stream};
use lmforge::server::serve;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PATIENCE: Duration = Duration::from_secs(10);

/// A server with a route that streams for ever and one that answers slowly.
async fn start(
    grace: Duration,
) -> (
    SocketAddr,
    oneshot::Sender<()>,
    JoinHandle<std::io::Result<()>>,
) {
    let app = Router::new()
        .route(
            "/stream",
            get(|| async {
                let first = stream::iter([Ok::<_, Infallible>(Event::default().data("x"))]);
                Sse::new(first.chain(stream::pending()))
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let stopped = async {
        let _ = stopped.await;
    };
    let server = tokio::spawn(serve(listener, None, app, stopped, grace));
    (address, stop, server)
}

#[tokio::test]
async fn an_open_live_stream_does_not_keep_the_daemon_from_stopping() {
    let (address, stop, server) = start(Duration::from_millis(50)).await;
    let mut response = reqwest::get(format!("http://{address}/stream"))
        .await
        .unwrap();
    response.chunk().await.unwrap();

    stop.send(()).unwrap();
    let ended = tokio::time::timeout(PATIENCE, server).await;
    ended.expect("still serving").unwrap().unwrap();
}

#[tokio::test]
async fn an_answer_on_its_way_is_finished_first() {
    let (address, stop, server) = start(PATIENCE).await;
    let request = tokio::spawn(reqwest::get(format!("http://{address}/slow")));
    // The request is in the handler before the server is told to stop.
    tokio::time::sleep(Duration::from_millis(100)).await;

    stop.send(()).unwrap();
    let answer = request.await.unwrap().unwrap().text().await.unwrap();
    assert_eq!(answer, "done");
    server.await.unwrap().unwrap();
}

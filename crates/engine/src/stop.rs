//! When the engine should stop: at Ctrl-C, or with the app that started it.

use std::io::Read;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::IntoResponse as _;
use tokio::sync::watch;

/// Done once the engine should stop. Every clone hears it.
#[derive(Clone)]
pub struct Stop(watch::Receiver<bool>);

impl Stop {
    /// `with_app`: the app holds the other end of stdin. The system closes it
    /// however the app ends, also in a crash.
    pub fn new(with_app: bool) -> Self {
        Self::on(with_app.then(std::io::stdin))
    }

    fn on(app: Option<impl Read + Send + 'static>) -> Self {
        let (tx, rx) = watch::channel(false);
        if let Some(mut app) = app {
            let tx = tx.clone();
            // A thread of its own: a read that waits would hold up the exit
            // of a tokio one.
            std::thread::spawn(move || {
                std::io::copy(&mut app, &mut std::io::sink()).ok();
                tx.send(true).ok();
            });
        }
        tokio::spawn(async move {
            tokio::signal::ctrl_c().await.ok();
            tx.send(true).ok();
        });
        Self(rx)
    }

    pub async fn wait(mut self) {
        // An error means nobody is left to say so, which can't happen: the
        // task above holds the sender until it has.
        self.0.wait_for(|stop| *stop).await.ok();
    }
}

/// Serves until `stop`. Open requests get `limit` to finish; the port is free
/// at once.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    stop: Stop,
    limit: std::time::Duration,
) -> std::io::Result<()> {
    let late = stop.clone();
    // The server leaves its open requests running when it is dropped. One of
    // them could still place an order while the engine saves for the last time.
    let (cut, is_cut) = watch::channel(false);
    let app = app.layer(from_fn(move |request: Request, next: Next| {
        let mut is_cut = is_cut.clone();
        async move {
            tokio::select! {
                biased;
                Ok(_) = is_cut.wait_for(|cut| *cut) => {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                answer = next.run(request) => answer,
            }
        }
    }));
    tokio::select! {
        served = axum::serve(listener, app)
            .with_graceful_shutdown(stop.wait())
            .into_future() => served,
        () = async {
            late.wait().await;
            tokio::time::sleep(limit).await;
            cut.send_replace(true);
        } => {
            tracing::warn!("a request was still open; stopping without it");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn it_stops_when_the_app_is_gone() {
        let (reader, writer) = std::io::pipe().unwrap();
        let stop = Stop::on(Some(reader));
        let quick = Duration::from_millis(50);
        assert!(timeout(quick, stop.clone().wait()).await.is_err());
        drop(writer);
        let slow = Duration::from_secs(5);
        assert!(timeout(slow, stop.clone().wait()).await.is_ok());
        // Whoever asks later hears it too.
        assert!(timeout(slow, stop.wait()).await.is_ok());
    }

    #[tokio::test]
    async fn a_stuck_request_does_not_hold_up_the_stop() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (reader, writer) = std::io::pipe().unwrap();
        let app = axum::Router::new();
        let limit = Duration::from_millis(100);
        let served = tokio::spawn(serve(listener, app, Stop::on(Some(reader)), limit));
        // Half a request, and then nothing.
        let mut stuck = tokio::net::TcpStream::connect(address).await.unwrap();
        stuck.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(writer);
        let ended = timeout(Duration::from_secs(3), served).await;
        ended.expect("it stops").unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_request_that_is_late_changes_nothing_after_the_stop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (reader, writer) = std::io::pipe().unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let handler = {
            let ran = ran.clone();
            move |_: String| async move { ran.store(true, Ordering::SeqCst) }
        };
        let app = axum::Router::new().route("/", axum::routing::post(handler));
        let limit = Duration::from_millis(100);
        let served = tokio::spawn(serve(listener, app, Stop::on(Some(reader)), limit));
        let mut late = tokio::net::TcpStream::connect(address).await.unwrap();
        let head = b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\na";
        late.write_all(head).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(writer);
        let ended = timeout(Duration::from_secs(3), served).await;
        ended.expect("it stops").unwrap().unwrap();
        // The rest of it, while the engine saves.
        late.write_all(b"b").await.ok();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_engine_started_by_hand_ignores_stdin() {
        let stop = Stop::on(None::<std::io::Empty>);
        let quick = Duration::from_millis(50);
        assert!(timeout(quick, stop.wait()).await.is_err());
    }
}

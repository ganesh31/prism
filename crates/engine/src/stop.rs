//! When the engine should stop: at Ctrl-C, or with the app that started it.

use std::io::Read;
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
    async fn an_engine_started_by_hand_ignores_stdin() {
        let stop = Stop::on(None::<std::io::Empty>);
        let quick = Duration::from_millis(50);
        assert!(timeout(quick, stop.wait()).await.is_err());
    }
}

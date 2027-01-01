//! Keeping the symbol master fresh (docs/SPEC.md, Symbol master).
//!
//! At startup the stored copy loads at once. A download is due when the
//! stored copy is from before the most recent 08:00 IST; while running, the
//! engine downloads again at 08:00 IST each day. A failed download keeps
//! the stored copy and tries again every 15 minutes.

use chrono::{DateTime, Utc};
use prism_core::ist_date;
use prism_store::Store;
use prism_symbols::{SymbolMaster, Symbols, refresh};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const RETRY: Duration = Duration::from_secs(15 * 60);

/// How often the scheduler looks at the wall clock. tokio's timers run on
/// the monotonic clock, which stops while a laptop sleeps, so one long
/// sleep could wake hours after 08:00 IST; a short tick never does.
const TICK: Duration = Duration::from_secs(60);

/// Mismatches past this many are named together in one warning.
const LOGGED_MISMATCHES: usize = 50;

/// How the symbol list stands, for the app. Clones share it.
#[derive(Clone, Default)]
pub struct Health(Arc<Mutex<Stands>>);

#[derive(Default)]
struct Stands {
    downloaded_at: Option<DateTime<Utc>>,
    error: Option<String>,
}

impl Health {
    /// Of a list downloaded at `at`.
    pub fn new(at: Option<DateTime<Utc>>) -> Self {
        Self(Arc::new(Mutex::new(Stands {
            downloaded_at: at,
            error: None,
        })))
    }

    pub fn note(&self, download: &anyhow::Result<DateTime<Utc>>) {
        let mut health = self.lock();
        match download {
            Ok(at) => {
                *health = Stands {
                    downloaded_at: Some(*at),
                    error: None,
                }
            }
            Err(e) => health.error = Some(e.to_string()),
        }
    }

    /// When the list in use was downloaded; `None` without one.
    pub fn downloaded_at(&self) -> Option<DateTime<Utc>> {
        self.lock().downloaded_at
    }

    /// Why the last download failed; `None` if it did not.
    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    fn lock(&self) -> MutexGuard<'_, Stands> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The stored copy and when it was downloaded (`None` with no copy).
pub fn load(store: &Store) -> anyhow::Result<(Symbols, Option<DateTime<Utc>>)> {
    let (rows, downloaded_at) = store.load_instruments()?;
    let downloaded_at = downloaded_at.filter(|_| !rows.is_empty());
    let symbols = Symbols::new(SymbolMaster::new(rows));
    tracing::info!(
        instruments = symbols.current().len(),
        downloaded_at = ?downloaded_at,
        due = refresh::is_due(downloaded_at, Utc::now()),
        "symbol master loaded"
    );
    Ok((symbols, downloaded_at))
}

/// Downloads both files, stores the joined table and swaps it in. Returns
/// the time recorded as the download time: when it started. `health` keeps
/// the outcome.
pub async fn download(
    store: &Store,
    symbols: &Symbols,
    client: &reqwest::Client,
    health: &Health,
) -> anyhow::Result<DateTime<Utc>> {
    let done = try_download(store, symbols, client).await;
    health.note(&done);
    done
}

async fn try_download(
    store: &Store,
    symbols: &Symbols,
    client: &reqwest::Client,
) -> anyhow::Result<DateTime<Utc>> {
    let now = Utc::now();
    let (rows, mismatches) = prism_symbols::fetch(client, ist_date(now)).await?;
    let saver = store.clone();
    let stored = rows.clone();
    tokio::task::spawn_blocking(move || saver.replace_instruments(&stored, now)).await??;
    let count = rows.len();
    symbols.replace(SymbolMaster::new(rows));
    // Logged once the new table is in use, so the outcome is true.
    for m in mismatches.iter().take(LOGGED_MISMATCHES) {
        tracing::warn!(
            instrument = %m.key, field = m.field, nuvama = %m.nuvama, dhan = %m.dhan,
            outcome = m.outcome(),
            "the brokers' files disagree"
        );
    }
    if mismatches.len() > LOGGED_MISMATCHES {
        let rest: Vec<String> = mismatches[LOGGED_MISMATCHES..]
            .iter()
            .map(|m| format!("{} ({})", m.key, m.field))
            .collect();
        tracing::warn!(
            more = rest.len(),
            instruments = %rest.join(", "),
            "more contracts where the brokers' files disagree"
        );
    }
    tracing::info!(instruments = count, "symbol master downloaded");
    Ok(now)
}

/// Downloads until one succeeds; returns its recorded time.
async fn download_until_done(
    store: &Store,
    symbols: &Symbols,
    client: &reqwest::Client,
    health: &Health,
) -> DateTime<Utc> {
    loop {
        match download(store, symbols, client, health).await {
            Ok(at) => return at,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "symbol master download failed; keeping the stored copy and trying again in 15 minutes"
                );
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// Runs for the life of the engine: downloads whenever the stored copy is
/// from before the latest 08:00 IST. The next wait is worked out from the
/// last download's own time, so a download that crosses 08:00, or a pause
/// across it, runs again at once instead of skipping a day. `first_wait`
/// holds off the first attempt (after a failed one at startup).
pub async fn keep_fresh(
    store: Store,
    symbols: Symbols,
    client: reqwest::Client,
    health: Health,
    mut last: Option<DateTime<Utc>>,
    first_wait: Duration,
) {
    tokio::time::sleep(first_wait).await;
    loop {
        let wait = refresh::wait_for_next(last, Utc::now());
        if wait.is_zero() {
            last = Some(download_until_done(&store, &symbols, &client, &health).await);
        } else {
            tokio::time::sleep(wait.min(TICK)).await;
        }
    }
}

/// How long the background task waits before its first attempt: the retry
/// delay after a failed startup download, otherwise none.
pub fn first_wait(startup_attempt_failed: bool) -> Duration {
    if startup_attempt_failed {
        RETRY
    } else {
        Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_download_shows_until_one_succeeds() {
        let health = Health::default();
        assert_eq!(health.error(), None);
        health.note(&Err(anyhow::anyhow!("no answer")));
        assert_eq!(health.clone().error().as_deref(), Some("no answer"));
        let at = Utc::now();
        health.note(&Ok(at));
        assert_eq!(health.downloaded_at(), Some(at));
        health.note(&Err(anyhow::anyhow!("no answer")));
        assert_eq!(health.downloaded_at(), Some(at), "still in use");
        health.note(&Ok(at));
        assert_eq!(health.error(), None);
    }
}

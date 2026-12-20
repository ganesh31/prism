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
use std::time::Duration;

const RETRY: Duration = Duration::from_secs(15 * 60);

/// Mismatches past this many are counted, not each logged.
const LOGGED_MISMATCHES: usize = 50;

/// The stored copy, and whether a download is due now.
pub fn load(store: &Store) -> anyhow::Result<(Symbols, bool)> {
    let (rows, downloaded_at) = store.load_instruments()?;
    let due = rows.is_empty() || refresh::is_due(downloaded_at, Utc::now());
    let symbols = Symbols::new(SymbolMaster::new(rows));
    tracing::info!(
        instruments = symbols.current().len(),
        downloaded_at = ?downloaded_at,
        due,
        "symbol master loaded"
    );
    Ok((symbols, due))
}

/// Downloads both files, stores the joined table and swaps it in. Returns
/// the time recorded as the download time: when it started.
pub async fn download(
    store: &Store,
    symbols: &Symbols,
    client: &reqwest::Client,
) -> anyhow::Result<DateTime<Utc>> {
    let now = Utc::now();
    let (rows, mismatches) = prism_symbols::fetch(client, ist_date(now)).await?;
    for m in mismatches.iter().take(LOGGED_MISMATCHES) {
        tracing::warn!(
            instrument = %m.key, field = m.field, nuvama = %m.nuvama, dhan = %m.dhan,
            "the brokers' files disagree; using Dhan's value"
        );
    }
    if mismatches.len() > LOGGED_MISMATCHES {
        tracing::warn!(
            more = mismatches.len() - LOGGED_MISMATCHES,
            "more contracts where the brokers' files disagree"
        );
    }
    let saver = store.clone();
    let stored = rows.clone();
    tokio::task::spawn_blocking(move || saver.replace_instruments(&stored, now)).await??;
    let count = rows.len();
    symbols.replace(SymbolMaster::new(rows));
    tracing::info!(instruments = count, "symbol master downloaded");
    Ok(now)
}

/// Downloads until one succeeds, and again if that one started before a
/// cutoff it finished after (a 07:59 download is stale at 08:01).
async fn download_until_fresh(store: &Store, symbols: &Symbols, client: &reqwest::Client) {
    loop {
        match download(store, symbols, client).await {
            Ok(at) if !refresh::is_due(Some(at), Utc::now()) => return,
            Ok(_) => tracing::info!("symbol master download crossed 08:00 IST; downloading again"),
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

/// Runs for the life of the engine: downloads now if `due`, then again
/// at each 08:00 IST.
pub async fn keep_fresh(store: Store, symbols: Symbols, client: reqwest::Client, due: bool) {
    if due {
        download_until_fresh(&store, &symbols, &client).await;
    }
    loop {
        let now = Utc::now();
        let wait = (refresh::next_cutoff(now) - now)
            .to_std()
            .unwrap_or_default();
        tokio::time::sleep(wait).await;
        download_until_fresh(&store, &symbols, &client).await;
    }
}

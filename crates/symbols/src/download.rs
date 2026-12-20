//! Downloading and reading both brokers' files.

use crate::{Mismatch, SymbolError, complete, dhan, join, nuvama};
use chrono::NaiveDate;
use prism_core::Instrument;
use std::time::Duration;

/// Both files can be tens of megabytes.
const TIMEOUT: Duration = Duration::from_secs(120);

async fn get(
    client: &reqwest::Client,
    what: &'static str,
    url: &str,
) -> Result<Vec<u8>, SymbolError> {
    let failed = |reason: String| SymbolError::Download { what, reason };
    let resp = client
        .get(url)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(failed(format!("answered {}", resp.status())));
    }
    Ok(resp
        .bytes()
        .await
        .map_err(|e| failed(e.to_string()))?
        .to_vec())
}

/// Downloads both files and joins them, leaving out contracts past expiry
/// on `today` (IST). Either file failing fails the whole fetch, so the
/// stored table is kept as it is.
pub async fn fetch(
    client: &reqwest::Client,
    today: NaiveDate,
) -> Result<(Vec<Instrument>, Vec<Mismatch>), SymbolError> {
    let (nuv, dh) = tokio::join!(
        get(client, "Nuvama contract file", nuvama::URL),
        get(client, "Dhan scrip master", dhan::URL),
    );
    let (nuv, dh) = (nuv?, dh?);
    // Reading about 30 MB of CSV takes a moment: off the async threads.
    tokio::task::spawn_blocking(move || {
        let nuv = nuvama::parse(&nuvama::unzip(&nuv)?[..])?;
        let dh = dhan::parse(&dh[..])?;
        complete(&nuv, &dh)?;
        let (mut rows, mismatches) = join(nuv, dh);
        rows.retain(|i| !i.is_expired(today));
        Ok((rows, mismatches))
    })
    .await
    .map_err(|e| SymbolError::Format {
        what: "contract files",
        reason: e.to_string(),
    })?
}

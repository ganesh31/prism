//! Downloading and reading both brokers' files.

use crate::{Mismatch, SymbolError, complete, dhan, join, nuvama};
use chrono::NaiveDate;
use prism_core::Instrument;
use std::time::Duration;

/// Both files can be tens of megabytes.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The most either download may be. In December 2026 Dhan's file was 29 MB
/// and Nuvama's zip 3.9 MB; a bigger answer is refused as it streams in, so
/// a broken or hostile upstream cannot use up the engine's memory.
pub const MAX_DOWNLOAD: usize = 256 * 1024 * 1024;

async fn get(
    client: &reqwest::Client,
    what: &'static str,
    url: &str,
) -> Result<Vec<u8>, SymbolError> {
    let failed = |reason: String| SymbolError::Download { what, reason };
    let mut resp = client
        .get(url)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(failed(format!("answered {}", resp.status())));
    }
    let too_big = || failed(format!("larger than {} MiB", MAX_DOWNLOAD >> 20));
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_DOWNLOAD as u64)
    {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| failed(e.to_string()))? {
        push_capped(&mut body, &chunk, MAX_DOWNLOAD).map_err(|()| too_big())?;
    }
    Ok(body)
}

/// Appends `chunk`, or fails once `buf` would pass `cap` bytes.
fn push_capped(buf: &mut Vec<u8>, chunk: &[u8], cap: usize) -> Result<(), ()> {
    if buf.len() + chunk.len() > cap {
        return Err(());
    }
    buf.extend_from_slice(chunk);
    Ok(())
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
        combine(nuv, dh, today)
    })
    .await
    .map_err(|e| SymbolError::Format {
        what: "contract files",
        reason: e.to_string(),
    })?
}

/// Drops expired contracts, then checks both files are complete and joins
/// them. In that order, so a stale file whose only futures or options have
/// expired is refused.
fn combine(
    mut nuvama: Vec<Instrument>,
    mut dhan: Vec<Instrument>,
    today: NaiveDate,
) -> Result<(Vec<Instrument>, Vec<Mismatch>), SymbolError> {
    nuvama.retain(|i| !i.is_expired(today));
    dhan.retain(|i| !i.is_expired(today));
    complete(&nuvama, &dhan)?;
    Ok(join(nuvama, dhan))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_with_only_expired_contracts_is_refused() {
        let nuv =
            nuvama::parse(&include_bytes!("../../../testdata/symbols/nuvama_instruments.csv")[..])
                .unwrap();
        let dh =
            dhan::parse(&include_bytes!("../../../testdata/symbols/dhan_scrip_master.csv")[..])
                .unwrap();
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        assert!(combine(nuv.clone(), dh.clone(), day(29)).is_ok());
        assert!(combine(nuv, dh, day(30)).is_err());
    }

    #[test]
    fn a_download_past_the_cap_is_refused() {
        let mut buf = Vec::new();
        assert!(push_capped(&mut buf, &[0; 6], 10).is_ok());
        assert!(push_capped(&mut buf, &[0; 4], 10).is_ok());
        assert!(push_capped(&mut buf, &[0; 1], 10).is_err());
        assert_eq!(buf.len(), 10);
    }
}

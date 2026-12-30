//! The stocks in an index, from Nuvama's ready-made watchlists.
//!
//! `GET {content}accounts/groups/symbols` answers with the symbols of one
//! group. The path and its parameters are those of `getWatchlistSymbols` in
//! Nuvama's official Python SDK `APIConnect` 2.0.13; OpenAlgo has no such
//! call. Asked by a group's name, Nuvama answers with no symbols: an index
//! group goes by its id, which is the index's own token.

use crate::api::BASE_CONTENT;
use crate::plugin::NuvamaPlugin;
use chrono::Utc;
use prism_broker::{BrokerError, BrokerResult};
use serde_json::Value;

/// The "Nifty 50" group.
pub const NIFTY_50: &str = "-29";

impl NuvamaPlugin {
    /// The Nuvama tokens (`1594_NSE`) of the stocks in an index group.
    pub async fn index_members(&self, group: &str) -> BrokerResult<Vec<String>> {
        let account = self.account();
        let (session, headers) = account.auth_headers(Utc::now())?;
        let (id, kind) = account.account_id_and_type()?;
        let network = |e: reqwest::Error| BrokerError::Network(e.without_url().to_string());
        let answer = account
            .http
            .get(format!("{BASE_CONTENT}accounts/groups/symbols"))
            .query(&[("accId", &*id), ("accTyp", &*kind), ("grpNm", group)])
            .headers(headers)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
            .map_err(network)?;
        let (status, text) = account.read_text(session, answer).await?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        members(&account.read_response(session, status, body)?)
    }
}

fn members(body: &Value) -> BrokerResult<Vec<String>> {
    let rows = body.pointer("/data/syLst").and_then(Value::as_array);
    let tokens: Vec<_> = rows
        .into_iter()
        .flatten()
        .filter_map(|row| Some(row.get("sym")?.as_str()?.to_owned()))
        .collect();
    if tokens.is_empty() {
        return Err(BrokerError::Decode(
            "Nuvama's index group has no symbols".into(),
        ));
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NIFTY: &str = include_str!("../../../testdata/nuvama/group_nifty50.json");
    const BY_NAME: &str = include_str!("../../../testdata/nuvama/group_by_name.json");

    #[test]
    fn an_index_group_gives_its_tokens() {
        let tokens = members(&serde_json::from_str(NIFTY).unwrap()).unwrap();
        assert_eq!(tokens.len(), 50);
        assert!(tokens.contains(&"1594_NSE".into()), "INFY");
    }

    #[test]
    fn a_group_without_symbols_is_an_error() {
        let body = serde_json::from_str(BY_NAME).unwrap();
        assert!(matches!(members(&body), Err(BrokerError::Decode(_))));
    }

    #[tokio::test]
    async fn nothing_is_asked_without_a_session() {
        let plugin = NuvamaPlugin::new(None, None);
        let answer = plugin.index_members(NIFTY_50).await;
        assert!(matches!(answer, Err(BrokerError::Unauthorized)));
        assert_eq!(plugin.session_id(), None);
    }
}

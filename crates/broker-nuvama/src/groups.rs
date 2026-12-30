//! The stocks in an index and their prices, from Nuvama's ready-made
//! watchlists.
//!
//! `GET {content}accounts/groups/symbols` answers with the symbols of one
//! group. The path and its parameters are those of `getWatchlistSymbols` in
//! Nuvama's official Python SDK `APIConnect` 2.0.13; OpenAlgo has no such
//! call. Asked by a group's name, Nuvama answers with no symbols: an index
//! group goes by its id, which is the index's own token.

use crate::api::BASE_CONTENT;
use crate::plugin::NuvamaPlugin;
use crate::stream::{Quote, quote_of};
use chrono::Utc;
use prism_broker::{BrokerError, BrokerResult};
use prism_core::{InstrumentKey, Tick};
use serde_json::Value;
use std::collections::HashMap;

/// The "Nifty 50" group.
pub const NIFTY_50: &str = "-29";
/// The "Nifty 500" group: the widest of NSE stocks.
pub const NIFTY_500: &str = "-44";

impl NuvamaPlugin {
    /// The Nuvama tokens (`1594_NSE`) of the stocks in an index group.
    pub async fn index_members(&self, group: &str) -> BrokerResult<Vec<String>> {
        members(&self.group(group).await?)
    }

    /// The last price of each of `wanted`, by Nuvama token, that is in an
    /// index group. One call, however many there are.
    pub async fn index_quotes(
        &self,
        group: &str,
        wanted: &HashMap<String, InstrumentKey>,
    ) -> BrokerResult<Vec<Tick>> {
        Ok(quotes(&self.group(group).await?, wanted))
    }

    async fn group(&self, group: &str) -> BrokerResult<Value> {
        let account = self.account();
        let (session, headers) = account.auth_headers(Utc::now())?;
        let (id, kind) = account.account_id_and_type()?;
        let network = |e: reqwest::Error| BrokerError::Network(e.without_url().to_string());
        let answer = account
            .http
            .get(format!("{BASE_CONTENT}accounts/groups/symbols"))
            .query(&[("accId", &*id), ("accTyp", &*kind), ("grpNm", group)])
            .headers(headers)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(network)?;
        let (status, text) = account.read_text(session, answer).await?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        account.read_response(session, status, body)
    }
}

fn rows(body: &Value) -> impl Iterator<Item = &Value> {
    let rows = body.pointer("/data/syLst").and_then(Value::as_array);
    rows.into_iter().flatten()
}

/// A stock without a price and its time is left out.
fn quotes(body: &Value, wanted: &HashMap<String, InstrumentKey>) -> Vec<Tick> {
    rows(body)
        .filter_map(quote_of)
        .filter_map(|q| tick_of(&q, wanted.get(&q.symbol)?))
        .collect()
}

/// `None` without a time. The volume is left out: a price asked for is not
/// a trade to count.
fn tick_of(q: &Quote, instrument: &InstrumentKey) -> Option<Tick> {
    Some(Tick {
        instrument: instrument.clone(),
        ltp: q.ltp,
        volume: None,
        time: q.time?,
        previous_close: q.previous_close,
    })
}

fn members(body: &Value) -> BrokerResult<Vec<String>> {
    let tokens: Vec<_> = rows(body)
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
    use prism_core::Exchange;
    use rust_decimal_macros::dec;

    const NIFTY: &str = include_str!("../../../testdata/nuvama/group_nifty50.json");
    const BY_NAME: &str = include_str!("../../../testdata/nuvama/group_by_name.json");

    #[test]
    fn an_index_group_gives_its_tokens() {
        let tokens = members(&serde_json::from_str(NIFTY).unwrap()).unwrap();
        assert_eq!(tokens.len(), 50);
        assert!(tokens.contains(&"1594_NSE".into()), "INFY");
    }

    #[test]
    fn an_index_group_gives_the_prices_wanted() {
        let key = |symbol: &str| InstrumentKey::new(Exchange::Nse, symbol);
        let wanted = HashMap::from([
            ("1594_NSE".to_owned(), key("INFY")),
            ("1_NSE".to_owned(), key("ELSEWHERE")),
        ]);
        let mut body: Value = serde_json::from_str(NIFTY).unwrap();
        let ticks = quotes(&body, &wanted);
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].instrument, key("INFY"));
        assert_eq!(ticks[0].ltp, dec!(1098.40));
        assert_eq!(ticks[0].previous_close, Some(dec!(1088.50)));
        // 09:17:19 IST.
        assert_eq!(ticks[0].time.to_rfc3339(), "2026-12-30T03:47:19+00:00");

        for row in body["data"]["syLst"].as_array_mut().unwrap() {
            row["ltp"] = "".into();
        }
        assert!(quotes(&body, &wanted).is_empty());
        let none = serde_json::from_str(BY_NAME).unwrap();
        assert!(quotes(&none, &wanted).is_empty());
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

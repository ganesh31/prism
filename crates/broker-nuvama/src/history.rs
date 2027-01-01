//! Candle history from Nuvama's charts endpoint (docs/SPEC.md, Nuvama data
//! and history, History).
//!
//! `POST {content}charts/v2/main/{M1|M5|M15|D1}/{exchange}/{asset}/{symbol}`
//! answers one page of candles, paged backwards with `ltt`. Per OpenAlgo,
//! which checked it live:
//!
//! - no `ltt`: the latest page, today included;
//! - `M1` with `ltt` = D: about 1500 candles up to the day before D
//!   (`M5` and `M15` too, asked on 1 Jan 2027);
//! - `D1` with `ltt` = D: about six years up to the end of the year before
//!   D's. Pages are whole years.
//!
//! Ported from OpenAlgo (https://github.com/marketcalls/openalgo, AGPL-3.0,
//! (c) Rajandran R / marketcalls), broker/nuvama/api/data.py and
//! broker/nuvama/mapping/exchange.py at commit 701f303. See NOTICE.

use crate::api::BASE_CONTENT;
use crate::plugin::Account;
use crate::stream::number;
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Days, Duration, DurationRound, NaiveDate, NaiveDateTime, Utc};
use prism_broker::{BrokerError, BrokerResult, CandlePage, HistorySource};
use prism_core::{Candle, Exchange, Instrument, InstrumentKey, InstrumentKind, Timeframe};
use prism_core::{ist, ist_date};
use serde_json::{Value, json};
use std::sync::Arc;

/// Given each charts answer by name, for test data (`--record-dir`).
pub type HistoryRecorder = Box<dyn Fn(&str, &Value) + Send + Sync>;

type Lookup = dyn Fn(&InstrumentKey) -> Option<Instrument> + Send + Sync;

pub struct NuvamaHistory {
    account: Arc<Account>,
    lookup: Box<Lookup>,
    record: Option<HistoryRecorder>,
}

impl NuvamaHistory {
    pub(crate) fn new(
        account: Arc<Account>,
        lookup: impl Fn(&InstrumentKey) -> Option<Instrument> + Send + Sync + 'static,
        record: Option<HistoryRecorder>,
    ) -> Self {
        Self {
            account,
            lookup: Box::new(lookup),
            record,
        }
    }
}

#[async_trait]
impl HistorySource for NuvamaHistory {
    fn id(&self) -> &'static str {
        crate::NUVAMA_ID
    }

    fn ready(&self) -> BrokerResult<()> {
        self.account.auth_headers(Utc::now()).map(|_| ())
    }

    async fn fetch_candles(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> BrokerResult<CandlePage> {
        let route = (self.lookup)(instrument)
            .and_then(|i| route(&i, timeframe))
            .ok_or_else(|| BrokerError::UnknownInstrument(instrument.clone()))?;
        let now = Utc::now();
        let ltt = page_before(timeframe, to, ist_date(now));
        let (session, headers) = self.account.auth_headers(now)?;
        let network = |e: reqwest::Error| BrokerError::Network(e.without_url().to_string());
        let answer = self
            .account
            .http
            .post(format!("{BASE_CONTENT}{route}"))
            .headers(headers)
            .json(&json!({ "chTyp": "Interval", "conti": false, "ltt": ltt }))
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
            .map_err(network)?;
        let (status, text) = self.account.read_text(session, answer).await?;
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);

        if let Some(record) = &self.record {
            let page = ltt.map_or("latest".into(), |d| d.to_string());
            let name = format!("history_{}_{}_{page}", instrument.symbol, code(timeframe));
            record(&name, &recordable(status, &body, |m| self.account.scrub(m)));
        }
        if let Some(why) = no_data(status, &body) {
            tracing::debug!(%instrument, why = self.account.scrub(&why), "no candles from Nuvama");
            return Ok(CandlePage::default());
        }
        let body = self.account.read_response(session, status, body)?;
        read_page(&body, timeframe, from, to)
    }
}

/// Nuvama's name for a timeframe.
fn code(tf: Timeframe) -> &'static str {
    match tf {
        Timeframe::Minute1 => "M1",
        Timeframe::Minute5 => "M5",
        Timeframe::Minute15 => "M15",
        Timeframe::Day1 => "D1",
    }
}

/// The charts path for an instrument; `None` when Nuvama does not list it
/// or Prism does not chart its exchange. The symbol master holds futures
/// and options on indices only, so a contract is never `FUTSTK`/`OPTSTK`.
fn route(i: &Instrument, tf: Timeframe) -> Option<String> {
    let (exchange, asset) = match (i.key.exchange, i.kind) {
        (Exchange::NseIndex, _) => ("INDEX", "INDEX"),
        (Exchange::Nse, _) => ("NSE", "EQUITY"),
        (Exchange::Nfo, InstrumentKind::Future) => ("NFO", "FUTIDX"),
        (Exchange::Nfo, InstrumentKind::Option) => ("NFO", "OPTIDX"),
        _ => return None,
    };
    let token = i.nuvama_token.as_deref()?;
    Some(format!(
        "charts/v2/main/{}/{exchange}/{asset}/{token}",
        code(tf)
    ))
}

/// The `ltt` whose page holds the bars just before `to`; `None` asks for
/// the latest page.
fn page_before(tf: Timeframe, to: DateTime<Utc>, today: NaiveDate) -> Option<NaiveDate> {
    let last = to - Duration::milliseconds(1);
    match tf.minutes() {
        Some(_) => {
            let day = ist_date(last);
            (day < today).then(|| day + Days::new(1))
        }
        None => {
            let year = last.date_naive().year();
            (year < today.year()).then(|| new_year(year + 1))
        }
    }
}

fn new_year(year: i32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, 1, 1).expect("1 January exists")
}

/// Nuvama's code for "No data available".
const NO_DATA: &str = "ETRD0009";

/// The refusal text if this answer means "no candles". Only [`NO_DATA`]
/// does. OpenAlgo takes any code with HTTP 222 or 2xx for it, but here an
/// empty page means nothing older, so a passing refusal must stay an error.
fn no_data(status: u16, body: &Value) -> Option<String> {
    let text = |p: &str| body.pointer(p).and_then(Value::as_str).unwrap_or_default();
    let code = text("/error/errCd");
    let empty = (200..300).contains(&status) && code == NO_DATA;
    empty.then(|| format!("{status} {code} {}", text("/error/errMsg")))
}

/// The candles and error of an answer, for a fixture. Nothing else is kept,
/// in case Nuvama echoes part of the request.
fn recordable(status: u16, body: &Value, scrub: impl Fn(&str) -> String) -> Value {
    let mut kept = serde_json::Map::new();
    if let Some(points) = body.pointer("/data/pltPnts") {
        kept.insert("data".into(), json!({ "pltPnts": points }));
    }
    if let Some(e) = body.get("error").filter(|e| !e.is_null()) {
        let text = |k: &str| e.get(k).and_then(Value::as_str).map(&scrub);
        kept.insert(
            "error".into(),
            json!({ "errCd": text("errCd"), "errMsg": text("errMsg") }),
        );
    }
    json!({ "status": status, "body": kept })
}

/// The bars of an answer that start in `[from, to)`, and where the next
/// older page begins.
fn read_page(
    body: &Value,
    tf: Timeframe,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> BrokerResult<CandlePage> {
    let (mut candles, bad) = decode(body, tf)?;
    let older = candles
        .first()
        .map(|c| match tf.minutes() {
            Some(_) => {
                let local = c.time.with_timezone(&ist());
                let midnight = local.date_naive().and_time(chrono::NaiveTime::MIN);
                // A page can start partway through a day; asking for the
                // rest of that day repeats some bars, which is harmless.
                if local.naive_local() <= midnight + Duration::minutes(9 * 60 + 15) {
                    midnight
                        .and_local_timezone(ist())
                        .single()
                        .expect("IST has no gaps")
                        .to_utc()
                } else {
                    c.time
                }
            }
            None => new_year(c.time.year())
                .and_time(chrono::NaiveTime::MIN)
                .and_utc(),
        })
        // Nothing before `to`: Nuvama repeated itself, so this is the end.
        .filter(|older| *older < to);
    let wanted = |t: DateTime<Utc>| from <= t && t < to;
    candles.retain(|c| wanted(c.time));
    Ok(CandlePage {
        candles,
        older,
        // The minute still forming, for one, is not asked for.
        unreadable: bad.into_iter().filter(|t| t.is_none_or(wanted)).count(),
    })
}

/// Readable bars, and where the unreadable ones start.
type Decoded = (Vec<Candle>, Vec<Option<DateTime<Utc>>>);

/// Every readable bar, oldest first, one per bar start; and the start of
/// each unreadable one, where that much can be read.
fn decode(body: &Value, tf: Timeframe) -> BrokerResult<Decoded> {
    if !body.is_object() {
        return Err(BrokerError::Decode("a chart answer is not JSON".into()));
    }
    let column = |name: &str| {
        body.pointer(&format!("/data/pltPnts/{name}"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    };
    // An empty page means nothing older, so a missing column must not pass
    // for an empty one.
    let required = |name: &str| {
        column(name)
            .ok_or_else(|| BrokerError::Decode(format!("a chart answer has no column {name:?}")))
    };
    let times = required("ltt")?;
    let prices = [
        required("open")?,
        required("high")?,
        required("low")?,
        required("close")?,
    ];
    let volumes = column("vol").unwrap_or_default();
    if prices.iter().any(|p| p.len() != times.len())
        // An index may have no volumes.
        || !(volumes.is_empty() || volumes.len() == times.len())
    {
        return Err(BrokerError::Decode(
            "a chart answer's columns differ in length".into(),
        ));
    }
    let start = |i: usize| bar_start(times[i].as_str()?, tf);
    let bar = |i: usize| -> Option<Candle> {
        let [open, high, low, close] = prices.map(|p| number(p.get(i)));
        Some(Candle {
            time: start(i)?,
            open: open?,
            high: high?,
            low: low?,
            close: close?,
            volume: number(volumes.get(i))
                .and_then(|v| v.trunc().try_into().ok())
                .unwrap_or(0),
        })
    };
    let mut bars = Vec::with_capacity(times.len());
    let mut bad = Vec::new();
    for i in 0..times.len() {
        match bar(i) {
            Some(c) => bars.push(c),
            None => bad.push(start(i)),
        }
    }
    if bars.is_empty() && !bad.is_empty() {
        return Err(BrokerError::Decode(
            "no bar in a chart answer is readable".into(),
        ));
    }
    // Stable, so bars with one stamp stay in the order they traded.
    bars.sort_by_key(|c| c.time);
    bars.dedup_by(|next, bar| {
        if next.time != bar.time {
            return false;
        }
        // Nuvama splits some minutes (often the last) into two bars with
        // one stamp; only both together agree with the daily candle.
        // OpenAlgo keeps the first. A bar sent twice is just a repeat.
        if tf != Timeframe::Day1 && next != bar {
            bar.high = bar.high.max(next.high);
            bar.low = bar.low.min(next.low);
            bar.close = next.close;
            bar.volume += next.volume;
        }
        true
    });
    Ok((bars, bad))
}

/// A bar's start from Nuvama's stamp, IST wall-clock text. A bar of minutes
/// is stamped with its close (09:16 for the first 1m one), a longer one still
/// forming with its last whole minute; a daily bar with its date, which becomes 00:00 UTC as in
/// OpenAlgo.
fn bar_start(stamp: &str, tf: Timeframe) -> Option<DateTime<Utc>> {
    let at = NaiveDateTime::parse_from_str(stamp.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    match tf.minutes() {
        Some(minutes) => (at - Duration::seconds(1))
            .and_local_timezone(ist())
            .single()?
            .to_utc()
            .duration_trunc(Duration::minutes(minutes.into()))
            .ok(),
        None => Some(at.date().and_time(chrono::NaiveTime::MIN).and_utc()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::utc;
    use crate::{Credentials, NuvamaPlugin};
    use prism_broker::BrokerPlugin;
    use rust_decimal_macros::dec;

    /// The body of a page recorded on 23 Dec 2026.
    fn recorded(name: &str) -> (u16, Value) {
        let path = format!(
            "{}/../../testdata/nuvama/history_{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let v: Value = serde_json::from_str(&text).unwrap();
        (v["status"].as_u64().unwrap() as u16, v["body"].clone())
    }

    fn read(name: &str, tf: Timeframe, from: &str, to: &str) -> CandlePage {
        let (status, body) = recorded(name);
        assert_eq!(no_data(status, &body), None);
        read_page(&body, tf, utc(from), utc(to)).unwrap()
    }

    #[test]
    fn a_recorded_minute_page_decodes() {
        let (from, to) = ("2026-10-24T18:30:00Z", "2026-11-01T18:30:00Z");
        let page = read("INFY_M1_2026-11-02", Timeframe::Minute1, from, to);
        let c = &page.candles;
        // Three days, less the minutes Nuvama has no bar for.
        assert_eq!(c.len(), 1121);
        assert_eq!(c[0].time, utc("2026-10-28T03:45:00Z"));
        assert!(c.windows(2).all(|w| w[0].time < w[1].time));
        assert_eq!(page.older, Some(utc("2026-10-27T18:30:00Z")));
    }

    #[test]
    fn a_minute_sent_as_two_bars_is_one_candle() {
        let (from, to) = ("2026-10-24T18:30:00Z", "2026-10-29T18:30:00Z");
        let page = read(
            "NIFTY29DEC26FUT_M1_2026-10-30",
            Timeframe::Minute1,
            from,
            to,
        );
        assert_eq!(page.candles.len(), 3 * 385);
        let at = utc("2026-10-27T10:09:00Z");
        let last = page.candles.iter().find(|c| c.time == at).unwrap();
        // The daily candle of 27 Oct closes at 22959.0 too.
        assert_eq!(
            (last.open, last.high, last.low, last.close, last.volume),
            (dec!(22960), dec!(22967), dec!(22959), dec!(22959), 3835)
        );
    }

    #[test]
    fn recorded_pages_of_longer_bars_decode() {
        let (from, to) = ("2026-01-01T00:00:00Z", "2026-11-09T18:30:00Z");
        for (name, tf, count, first, older) in [
            (
                "INFY_M5_2026-11-10",
                Timeframe::Minute5,
                1442,
                "2026-10-13T03:45:00Z",
                "2026-10-12T18:30:00Z",
            ),
            (
                "INFY_M15_2026-11-10",
                Timeframe::Minute15,
                1481,
                "2026-08-14T03:45:00Z",
                "2026-08-13T18:30:00Z",
            ),
        ] {
            let page = read(name, tf, from, to);
            assert_eq!(page.candles.len(), count, "{name}");
            assert_eq!(page.candles[0].time, utc(first), "{name}");
            assert_eq!(page.older, Some(utc(older)), "{name}");
            let last = page.candles.last().unwrap();
            let end = last.time + Duration::minutes(tf.minutes().unwrap().into());
            assert_eq!(end, utc("2026-11-09T10:00:00Z"), "{name}");
        }
    }

    #[test]
    fn a_recorded_daily_page_decodes() {
        let (from, to) = ("2021-12-23T00:00:00Z", "2026-12-24T00:00:00Z");
        let page = read("INFY_D1_latest", Timeframe::Day1, from, to);
        assert_eq!(page.candles.len(), 1241);
        // Today's bar carries the time it was last updated.
        let today = page.candles.last().unwrap();
        assert_eq!(today.time, utc("2026-12-23T00:00:00Z"));
        assert_eq!((today.close, today.volume), (dec!(1106), 4656985));
        // Nuvama sent this day twice; it counts once.
        let twice = utc("2024-12-04T00:00:00Z");
        let day = page.candles.iter().find(|c| c.time == twice).unwrap();
        assert_eq!(day.volume, 4705573);
        assert_eq!(page.older, Some(utc("2021-01-01T00:00:00Z")));
    }

    #[test]
    fn a_recorded_refusal_means_no_data() {
        let (status, body) = recorded("NIFTY29DEC26FUT_D1_2026-01-01");
        assert_eq!(
            no_data(status, &body).as_deref(),
            Some("222 ETRD0009 No data available")
        );
    }

    /// Shaped by hand, for cases no recorded page has.
    fn answer(stamps: &[&str]) -> Value {
        let n = stamps.len();
        json!({ "data": { "pltPnts": {
            "ltt": stamps,
            "open": vec![1500.05; n],
            "high": vec!["1,510.10"; n],
            "low": vec![1499; n],
            "close": vec![1505.5; n],
            "vol": vec![1200; n],
        }}})
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn instrument(exchange: Exchange, kind: InstrumentKind, token: Option<&str>) -> Instrument {
        Instrument {
            key: InstrumentKey::new(exchange, "X"),
            name: "X".into(),
            exchange_token: "1".into(),
            isin: None,
            kind,
            expiry: None,
            strike: None,
            option_type: None,
            lot_size: 1,
            tick_size: dec!(0.05),
            nuvama_token: token.map(str::to_owned),
            dhan_security_id: None,
        }
    }

    #[test]
    fn a_minute_bar_moves_from_its_close_to_its_start() {
        let m = |s| bar_start(s, Timeframe::Minute1).unwrap();
        // The first bar closes 09:16 IST and starts 09:15 (03:45 UTC).
        assert_eq!(m("2026-12-18 09:16:00"), utc("2026-12-18T03:45:00Z"));
        assert_eq!(m("2026-12-18 15:30:00"), utc("2026-12-18T09:59:00Z"));
        // A stamp within a bar, as one still forming has.
        assert_eq!(m("2026-12-18 09:16:20"), utc("2026-12-18T03:46:00Z"));
        for stamp in ["2026-12-18 00:00:00", "2026-12-18 15:30:00"] {
            assert_eq!(
                bar_start(stamp, Timeframe::Day1),
                Some(utc("2026-12-18T00:00:00Z"))
            );
        }
        assert_eq!(bar_start("yesterday", Timeframe::Day1), None);
    }

    #[test]
    fn longer_bars_move_from_their_close_to_their_start() {
        let first = utc("2026-12-18T03:45:00Z");
        let five = |s| bar_start(s, Timeframe::Minute5).unwrap();
        assert_eq!(five("2026-12-18 09:20:00"), first);
        // A stamp within a bar, as one still forming has.
        assert_eq!(five("2026-12-18 09:21:07"), utc("2026-12-18T03:50:00Z"));
        let fifteen = |s| bar_start(s, Timeframe::Minute15).unwrap();
        assert_eq!(fifteen("2026-12-18 09:30:00"), first);
        assert_eq!(fifteen("2026-12-18 15:30:00"), utc("2026-12-18T09:45:00Z"));
        assert_eq!(fifteen("2026-12-18 09:30:01"), utc("2026-12-18T04:00:00Z"));
    }

    #[test]
    fn longer_bars_are_paged_and_merged_like_minutes() {
        let body = answer(&[
            "2026-12-18 09:20:00",
            "2026-12-18 09:25:00",
            "2026-12-18 09:25:00",
        ]);
        let mut split = body.clone();
        split["data"]["pltPnts"]["vol"] = json!([1200, 1000, 30]);
        let (from, to) = (utc("2026-12-01T00:00:00Z"), utc("2026-12-19T00:00:00Z"));
        let page = read_page(&split, Timeframe::Minute5, from, to).unwrap();
        let volumes: Vec<_> = page.candles.iter().map(|c| c.volume).collect();
        assert_eq!(volumes, [1200, 1030]);
        assert_eq!(page.older, Some(utc("2026-12-17T18:30:00Z")));
        let before = page_before(Timeframe::Minute15, page.older.unwrap(), day("2026-12-24"));
        assert_eq!(before, Some(day("2026-12-18")));
    }

    #[test]
    fn each_timeframe_has_nuvamas_code() {
        let infy = instrument(Exchange::Nse, InstrumentKind::Equity, Some("1594_NSE"));
        for (tf, code) in [(Timeframe::Minute5, "M5"), (Timeframe::Minute15, "M15")] {
            let path = format!("charts/v2/main/{code}/NSE/EQUITY/1594_NSE");
            assert_eq!(route(&infy, tf), Some(path));
        }
    }

    #[test]
    fn a_page_is_decoded_in_order_without_repeats() {
        let page = read_page(
            &answer(&[
                "2026-12-18 09:17:00",
                "2026-12-18 09:16:00",
                "2026-12-18 09:17:00",
            ]),
            Timeframe::Minute1,
            utc("2026-12-01T00:00:00Z"),
            utc("2026-12-19T00:00:00Z"),
        )
        .unwrap();
        assert_eq!(page.candles.len(), 2);
        let first = &page.candles[0];
        assert_eq!(first.time, utc("2026-12-18T03:45:00Z"));
        assert_eq!(
            (first.open, first.high, first.low, first.close, first.volume),
            (dec!(1500.05), dec!(1510.10), dec!(1499), dec!(1505.5), 1200)
        );
        // It starts at the open, so the day before is next.
        assert_eq!(page.older, Some(utc("2026-12-17T18:30:00Z")));
    }

    #[test]
    fn a_page_cut_partway_through_a_day_is_continued_there() {
        let read = |to| {
            read_page(
                &answer(&["2026-12-18 11:01:00", "2026-12-18 11:02:00"]),
                Timeframe::Minute1,
                utc("2026-12-01T00:00:00Z"),
                utc(to),
            )
            .unwrap()
        };
        let cut = utc("2026-12-18T05:30:00Z");
        let page = read("2026-12-19T00:00:00Z");
        assert_eq!(page.older, Some(cut));
        // Asked again up to there, that whole day is requested once more.
        assert_eq!(
            page_before(Timeframe::Minute1, cut, day("2026-12-24")),
            Some(day("2026-12-19"))
        );
        // The same page back means there is nothing older.
        let repeat = read("2026-12-18T05:30:00Z");
        assert_eq!(repeat, CandlePage::default());
    }

    #[test]
    fn daily_pages_are_whole_years() {
        let page = read_page(
            &answer(&["2021-01-01 00:00:00", "2026-12-23 00:00:00"]),
            Timeframe::Day1,
            utc("2021-12-23T00:00:00Z"),
            utc("2026-12-24T00:00:00Z"),
        )
        .unwrap();
        // The bar before `from` is left out.
        assert_eq!(page.candles.len(), 1);
        let older = page.older.unwrap();
        assert_eq!(older, utc("2021-01-01T00:00:00Z"));
        let today = day("2026-12-23");
        assert_eq!(
            page_before(Timeframe::Day1, older, today),
            Some(day("2021-01-01"))
        );
        assert_eq!(
            page_before(Timeframe::Day1, utc("2026-12-24T00:00:00Z"), today),
            None
        );
    }

    #[test]
    fn the_latest_minutes_need_no_ltt() {
        // 13:00 IST today, and 00:00 IST today (so up to yesterday).
        let today = day("2026-12-23");
        let tf = Timeframe::Minute1;
        assert_eq!(page_before(tf, utc("2026-12-23T07:30:00Z"), today), None);
        assert_eq!(
            page_before(tf, utc("2026-12-22T18:30:00Z"), today),
            Some(today)
        );
    }

    #[test]
    fn no_data_is_not_an_error_but_a_broken_answer_is() {
        let refused = json!({"error": {"errCd": NO_DATA, "errMsg": "No data"}});
        assert!(no_data(222, &refused).is_some());
        assert!(no_data(200, &refused).is_some());
        for status in [401, 429, 503] {
            assert!(no_data(status, &refused).is_none(), "{status}");
        }
        assert!(no_data(200, &answer(&[])).is_none());
        // Any other refusal may pass, so it does not mean the end.
        let other = json!({"error": {"errCd": "E1", "errMsg": "Try again"}});
        for status in [200, 222] {
            assert!(no_data(status, &other).is_none(), "{status}");
            let read = crate::plugin::read_response(status, other.clone());
            assert!(matches!(read, Err(BrokerError::Rejected(_))), "{status}");
        }

        let decode = |v: &Value| decode(v, Timeframe::Minute1).map(|(bars, _)| bars);
        assert!(decode(&answer(&[])).unwrap().is_empty());
        assert!(decode(&Value::Null).is_err());
        assert!(decode(&answer(&["not a time"])).is_err());
        let mut short = answer(&["2026-12-18 09:16:00"]);
        short["data"]["pltPnts"]["close"] = json!([]);
        assert!(decode(&short).is_err());
        // Missing columns are not an empty page.
        assert!(decode(&json!({ "data": null })).is_err());
        let mut missing = answer(&[]);
        missing["data"]["pltPnts"]["close"] = Value::Null;
        assert!(decode(&missing).is_err());
        // An index without volumes.
        let mut index = answer(&["2026-12-18 09:16:00"]);
        index["data"]["pltPnts"]["vol"] = json!([]);
        assert_eq!(decode(&index).unwrap()[0].volume, 0);
    }

    #[test]
    fn unreadable_bars_in_the_range_are_counted() {
        let mut body = answer(&[
            "2026-12-18 09:16:00",
            "2026-12-18 09:17:00",
            "2026-12-18 09:18:00",
            "2026-12-18 09:18:20",
        ]);
        body["data"]["pltPnts"]["close"][1] = Value::Null;
        body["data"]["pltPnts"]["close"][3] = Value::Null;
        // 09:18 is still forming, so only 09:16 is missed.
        let (from, to) = (utc("2026-12-01T00:00:00Z"), utc("2026-12-18T03:48:00Z"));
        let page = read_page(&body, Timeframe::Minute1, from, to).unwrap();
        assert_eq!((page.candles.len(), page.unreadable), (2, 1));
        body["data"]["pltPnts"]["ltt"][3] = json!("not a time");
        let page = read_page(&body, Timeframe::Minute1, from, to).unwrap();
        assert_eq!(page.unreadable, 2);
    }

    #[test]
    fn routes_follow_openalgo() {
        let path = |e, k, t| route(&instrument(e, k, t), Timeframe::Minute1);
        use InstrumentKind as K;
        assert_eq!(
            path(Exchange::NseIndex, K::Index, Some("-29")).unwrap(),
            "charts/v2/main/M1/INDEX/INDEX/-29"
        );
        assert_eq!(
            path(Exchange::Nse, K::Equity, Some("1594_NSE")).unwrap(),
            "charts/v2/main/M1/NSE/EQUITY/1594_NSE"
        );
        assert!(
            path(Exchange::Nfo, K::Future, Some("1_NFO"))
                .unwrap()
                .contains("/NFO/FUTIDX/")
        );
        assert!(
            path(Exchange::Nfo, K::Option, Some("1_NFO"))
                .unwrap()
                .contains("/NFO/OPTIDX/")
        );
        assert_eq!(path(Exchange::Nse, K::Equity, None), None);
    }

    #[test]
    fn a_recording_keeps_candles_and_the_error_only() {
        let mut body = answer(&["2026-12-18 09:16:00"]);
        body["echo"] = json!("KEY-1");
        body["error"] = json!({"errCd": "E1", "errMsg": "bad KEY-1", "id": "KEY-1"});
        let kept = recordable(200, &body, |m| m.replace("KEY-1", "[redacted]"));
        assert!(!kept.to_string().contains("KEY-1"), "{kept}");
        assert_eq!(kept["body"]["data"], body["data"]);
        assert_eq!(kept["body"]["error"]["errMsg"], "bad [redacted]");
    }

    #[tokio::test]
    async fn no_request_without_a_session_or_a_listing() {
        let creds = Credentials {
            api_key: "k".to_owned().into(),
            api_secret: "s".to_owned().into(),
        };
        let p = NuvamaPlugin::new(Some(creds), None);
        assert!(!p.capabilities().history && p.history().is_none());
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        let known = infy.clone();
        let p = p.with_history(
            move |k| {
                (*k == known)
                    .then(|| instrument(Exchange::Nse, InstrumentKind::Equity, Some("1594_NSE")))
            },
            None,
        );
        assert!(p.capabilities().history);
        let source = p.history().unwrap();
        assert!(matches!(source.ready(), Err(BrokerError::Unauthorized)));
        let (from, to) = (utc("2026-12-18T00:00:00Z"), utc("2026-12-19T00:00:00Z"));
        let fetch = |k: InstrumentKey| {
            let source = source.clone();
            async move { source.fetch_candles(&k, Timeframe::Day1, from, to).await }
        };
        assert!(matches!(fetch(infy).await, Err(BrokerError::Unauthorized)));
        let other = InstrumentKey::new(Exchange::Nse, "OTHER");
        assert!(matches!(
            fetch(other).await,
            Err(BrokerError::UnknownInstrument(_))
        ));
    }
}

//! The history service and `GET /api/v1/history` (docs/SPEC.md, Nuvama data
//! and history, History).
//!
//! No candle is stored (docs/adr/0007): each answer comes from the data
//! broker, a page at a time, and says where the page before it ends. Pages
//! are whole days, so candles built from smaller ones are never cut short.
//!
//! Paging, pacing and back-off after a 429 are here, once, for whichever
//! broker is the data source.

use crate::{Shared, authorized, error, unauthorized};
use axum::Json;
use axum::extract::{Query, State, rejection::QueryRejection};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use chrono::{DateTime, Days, Duration, DurationRound, NaiveDate, NaiveTime, Utc};
use prism_broker::{BrokerError, CandlePage, HistorySource};
use prism_core::{Candle, Exchange, InstrumentKey, Timeframe, ist, ist_date};
use prism_feed::{MarketHours, aggregate};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration as Wait;
use tokio::sync::OnceCell;
use tokio::time::Instant;

/// Between two requests: 8 a second, as in OpenAlgo.
const PACE: Wait = Wait::from_millis(125);
/// After a 429; doubled each time.
const FIRST_BACKOFF: Wait = Wait::from_secs(1);
const RATE_LIMIT_TRIES: u32 = 5;

/// Whole days of candles, oldest first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    pub candles: Vec<Candle>,
    /// The last day of the page before; `None` if the broker has nothing
    /// older.
    pub older: Option<NaiveDate>,
}

type Answer = Result<Arc<Page>, Arc<BrokerError>>;
/// An instrument's candles of one size, up to and with a day.
type PageId = (InstrumentKey, Timeframe, NaiveDate);

/// What a request brought.
#[derive(Clone)]
enum Fetched {
    Whole(Arc<Page>),
    /// Candles that could not be read are missing from it.
    Holed(Arc<Page>),
    Failed(Arc<BrokerError>),
}

/// Shared by everyone who asks for the same page while it is on its way.
type Coming = Arc<OnceCell<Fetched>>;

/// A page somebody asked for. From `Coming` it becomes `Kept`, or is
/// forgotten and asked for again the next time.
#[derive(Clone)]
enum Asked {
    Coming(Coming),
    /// Whole, and of days that are over: it can't change any more.
    Kept(Arc<Page>),
}

/// The pages asked for on one day.
#[derive(Default)]
struct Pages {
    day: NaiveDate,
    asked: HashMap<PageId, Asked>,
}

impl Pages {
    /// A request has ended. Does nothing if `id` is no longer waiting for it.
    fn settle(&mut self, id: &PageId, coming: &Coming, fetched: &Fetched) {
        let waits = |asked: &Asked| matches!(asked, Asked::Coming(c) if Arc::ptr_eq(c, coming));
        if !self.asked.get(id).is_some_and(waits) {
            return;
        }
        match fetched {
            Fetched::Whole(page) if id.2 < self.day => {
                self.asked.insert(id.clone(), Asked::Kept(page.clone()));
            }
            _ => {
                self.asked.remove(id);
            }
        }
    }
}

pub struct History {
    source: Arc<dyn HistorySource>,
    hours: Arc<MarketHours>,
    pages: Mutex<Pages>,
    /// When the next request may go out.
    next_slot: Mutex<Option<Instant>>,
    pace: Wait,
    backoff: Wait,
}

impl History {
    pub fn new(source: Arc<dyn HistorySource>, hours: Arc<MarketHours>) -> Self {
        Self {
            source,
            hours,
            pages: Mutex::default(),
            next_slot: Mutex::default(),
            pace: PACE,
            backoff: FIRST_BACKOFF,
        }
    }

    /// The candles from `start` to `end`, or without a `start` the one page
    /// that goes up to `end`.
    async fn candles(
        &self,
        key: &InstrumentKey,
        interval: Interval,
        start: Option<NaiveDate>,
        end: NaiveDate,
        now: DateTime<Utc>,
    ) -> Result<Page, Arc<BrokerError>> {
        let tf = interval.source();
        let newest = self.page(key, tf, end, now).await?;
        let (mut candles, mut older) = (newest.candles.clone(), newest.older);
        if let Some(start) = start {
            let mut before = vec![];
            while let Some(end) = older.filter(|day| *day >= start) {
                let page = self.page(key, tf, end, now).await?;
                older = page.older;
                before.push(page);
            }
            let before = before.iter().rev().flat_map(|page| &page.candles);
            candles = before.chain(&candles).cloned().collect();
            let held = candles.len();
            candles.retain(|c| ist_date(c.time) >= start);
            if older.is_some() || candles.len() < held {
                older = start.pred_opt();
            }
        }
        if let Interval::Minutes(n) = interval {
            candles = aggregate(&candles, n, |date| self.first_bar(key, tf, date));
        }
        Ok(Page { candles, older })
    }

    /// The page of whole days up to and with `end`. Everyone asking for it
    /// while it is on its way gets the same answer.
    async fn page(
        &self,
        key: &InstrumentKey,
        tf: Timeframe,
        end: NaiveDate,
        now: DateTime<Utc>,
    ) -> Answer {
        let today = ist_date(now);
        let end = end.min(today);
        let id = (key.clone(), tf, end);
        let asked = {
            let mut pages = self.pages();
            if pages.day != today {
                *pages = Pages {
                    day: today,
                    asked: HashMap::new(),
                };
            }
            let new = || Asked::Coming(Coming::default());
            pages.asked.entry(id.clone()).or_insert_with(new).clone()
        };
        let coming = match asked {
            // Charts need a login, also for what is here already.
            Asked::Kept(page) => return self.source.ready().map(|()| page).map_err(Arc::new),
            Asked::Coming(coming) => coming,
        };
        let fetched = coming.get_or_init(|| self.fetch(key, tf, end)).await;
        self.pages().settle(&id, &coming, fetched);
        match fetched.clone() {
            Fetched::Whole(page) | Fetched::Holed(page) => Ok(page),
            Fetched::Failed(error) => Err(error),
        }
    }

    fn pages(&self) -> MutexGuard<'_, Pages> {
        self.pages.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One request, paced, and tried again after a 429.
    async fn fetch(&self, key: &InstrumentKey, tf: Timeframe, end: NaiveDate) -> Fetched {
        let to = day_start(tf, end + Days::new(1));
        let mut backoff = self.backoff;
        let mut tries = 1;
        let mut page = loop {
            self.wait_for_slot().await;
            let page = self.source.fetch_candles(key, tf, DateTime::UNIX_EPOCH, to);
            match page.await {
                Err(BrokerError::RateLimited) if tries < RATE_LIMIT_TRIES => {
                    tracing::warn!(instrument = %key, retry_in = ?backoff, "history is rate limited");
                    tokio::time::sleep(backoff).await;
                    backoff *= 2;
                    tries += 1;
                }
                Err(error) => return Fetched::Failed(Arc::new(error)),
                Ok(page) => break page,
            }
        };
        let holed = page.unreadable > 0;
        if holed {
            tracing::warn!(instrument = %key, count = page.unreadable, "candles that can't be read were left out");
        }
        if tf != Timeframe::Day1 {
            self.drop_pre_open(key, tf, &mut page.candles);
        }
        let page = Arc::new(whole_days(tf, page));
        match holed {
            true => Fetched::Holed(page),
            false => Fetched::Whole(page),
        }
    }

    /// Waits until another request may go to the broker.
    pub async fn wait_for_slot(&self) {
        let slot = {
            let mut next = self
                .next_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let slot = next.map_or(Instant::now(), |n| n.max(Instant::now()));
            *next = Some(slot + self.pace);
            slot
        };
        tokio::time::sleep_until(slot).await;
    }

    /// When the first bar of `date`'s session starts, `None` without one.
    /// Bars of minutes go by the clock: a session that opens at 14:20 has
    /// its first 15m bar at 14:15.
    fn first_bar(
        &self,
        key: &InstrumentKey,
        tf: Timeframe,
        date: NaiveDate,
    ) -> Option<DateTime<Utc>> {
        let (open, _) = self.hours.session_on(key, date)?;
        let size = Duration::minutes(tf.minutes()?.into());
        // IST is a whole number of quarter hours from UTC.
        open.duration_trunc(size).ok()
    }

    /// Drops bars before the session open. Nuvama reports the pre-open
    /// match on special sessions; its prices fall outside the daily
    /// candle's range, so folding them into the first bar (as OpenAlgo
    /// does) would give the day a false open, high and low.
    fn drop_pre_open(&self, key: &InstrumentKey, tf: Timeframe, candles: &mut Vec<Candle>) {
        let mut session: Option<(NaiveDate, Option<DateTime<Utc>>)> = None;
        candles.retain(|c| {
            let date = ist_date(c.time);
            let first = match session {
                Some((d, first)) if d == date => first,
                _ => self.first_bar(key, tf, date),
            };
            session = Some((date, first));
            first.is_none_or(|first| c.time >= first)
        });
    }
}

/// Writes each charts answer to `dir` for test data.
pub fn recorder(dir: PathBuf) -> prism_broker_nuvama::HistoryRecorder {
    Box::new(move |name, answer| {
        let path = dir.join(format!("{name}.json"));
        match std::fs::write(&path, format!("{answer}\n")) {
            Ok(()) => tracing::info!(path = %path.display(), "recorded a page of history"),
            Err(e) => {
                tracing::warn!(path = %path.display(), %e, "could not record a page of history")
            }
        }
    })
}

/// `GET /api/v1/history?symbol=…&exchange=…&interval=…&start_date=…&end_date=…`,
/// in OpenAlgo's names. The dates are IST and both included; without
/// `start_date` the answer is one page.
#[derive(Deserialize)]
pub struct HistoryQuery {
    symbol: String,
    exchange: Exchange,
    interval: Interval,
    start_date: Option<NaiveDate>,
    end_date: Option<NaiveDate>,
}

/// `5m`, `1h`, or `D` (also `1D`), as OpenAlgo writes them; any number of
/// minutes or hours up to one full session.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "String")]
enum Interval {
    Minutes(u32),
    Day,
}

impl TryFrom<String> for Interval {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        let unknown = || format!("unknown interval {s:?}: use e.g. 1m, 75m, 1h or D");
        if s == "D" || s == "1D" {
            return Ok(Self::Day);
        }
        let (count, unit) = match (s.strip_suffix('m'), s.strip_suffix('h')) {
            (Some(count), _) => (count, 1),
            (_, Some(count)) => (count, 60),
            _ => return Err(unknown()),
        };
        let digits = count.bytes().all(|b| b.is_ascii_digit());
        count
            .parse::<u32>()
            .ok()
            .filter(|n| digits && *n > 0)
            .and_then(|n| n.checked_mul(unit))
            .map(Self::Minutes)
            .ok_or_else(unknown)
    }
}

impl Interval {
    /// What it is built from: the largest candles that divide it.
    fn source(self) -> Timeframe {
        match self {
            Self::Minutes(n) if n % 15 == 0 => Timeframe::Minute15,
            Self::Minutes(n) if n % 5 == 0 => Timeframe::Minute5,
            Self::Minutes(_) => Timeframe::Minute1,
            Self::Day => Timeframe::Day1,
        }
    }
}

/// One candle, in OpenAlgo's field names; `timestamp` is the bar's start in
/// Unix seconds, prices are text like everywhere in this API.
fn row(c: &Candle) -> serde_json::Value {
    json!({
        "timestamp": c.time.timestamp(),
        "open": c.open,
        "high": c.high,
        "low": c.low,
        "close": c.close,
        "volume": c.volume,
    })
}

/// Where a bar of `tf` on `date` can first start: IST midnight, or for a
/// daily bar its stamp, 00:00 UTC of the date.
fn day_start(tf: Timeframe, date: NaiveDate) -> DateTime<Utc> {
    let midnight = date.and_time(NaiveTime::MIN);
    match tf {
        Timeframe::Day1 => midnight.and_utc(),
        _ => midnight
            .and_local_timezone(ist())
            .single()
            .expect("IST has no gaps")
            .to_utc(),
    }
}

/// Leaves a day cut off at the old end to the page before. A day that is
/// all there is stays, so reading back always comes to an end.
fn whole_days(tf: Timeframe, page: CandlePage) -> Page {
    let mut candles = page.candles;
    let Some(from) = page.older else {
        return Page {
            candles,
            older: None,
        };
    };
    let first = ist_date(from);
    let later = |c: &Candle| ist_date(c.time) > first;
    let cut_off = from > day_start(tf, first) && candles.iter().any(later);
    if cut_off {
        candles.retain(later);
    }
    let older = if cut_off {
        Some(first)
    } else {
        first.pred_opt()
    };
    Page { candles, older }
}

pub async fn get_history(
    State(st): State<Shared>,
    headers: HeaderMap,
    q: Result<Query<HistoryQuery>, QueryRejection>,
) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    let invalid = |msg: String| error(StatusCode::BAD_REQUEST, "invalid_request", msg);
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => return invalid(e.body_text()),
    };
    let key = InstrumentKey::new(q.exchange, q.symbol.trim().to_uppercase());
    let now = Utc::now();
    let today = ist_date(now);
    if let (Interval::Minutes(n), Some(full)) =
        (q.interval, st.history.hours.full_session(&key, today))
        && i64::from(n) > full
    {
        return invalid(format!("an interval is at most one session, {full}m"));
    }
    let end = q.end_date.unwrap_or(today);
    if q.start_date.is_some_and(|start| start > end) {
        return invalid("start_date is after end_date".into());
    }
    if st.symbols.current().get(&key).is_none() {
        let unknown = format!("{key} is not in the symbol master");
        return error(StatusCode::BAD_REQUEST, "unknown_symbol", unknown);
    }
    let read = st.history.candles(&key, q.interval, q.start_date, end, now);
    match read.await {
        Ok(page) => (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "data": page.candles.iter().map(row).collect::<Vec<_>>(),
                "older": page.older,
            })),
        ),
        Err(e) => match &*e {
            BrokerError::Unauthorized => error(
                StatusCode::CONFLICT,
                "not_logged_in",
                "Nuvama is not logged in, and charts come from it",
            ),
            BrokerError::UnknownInstrument(_) => {
                error(StatusCode::BAD_REQUEST, "unknown_symbol", e)
            }
            _ => {
                tracing::warn!(instrument = %key, error = %e, "history could not be read");
                error(StatusCode::BAD_GATEWAY, "broker_unavailable", e)
            }
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ws::tests::listed;
    use async_trait::async_trait;
    use prism_broker::BrokerResult;
    use prism_calendar::Calendar;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    const M1: Timeframe = Timeframe::Minute1;
    const M15: Timeframe = Timeframe::Minute15;
    const QUARTER: Interval = Interval::Minutes(15);

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn bar(time: DateTime<Utc>, close: Decimal) -> Candle {
        Candle {
            time,
            open: dec!(100),
            high: dec!(110),
            low: dec!(90),
            close,
            volume: 10,
        }
    }

    /// The 25 quarter hours of each day from 09:15 IST.
    fn quarters(days: &[&str]) -> Vec<Candle> {
        let open = |d: &&str| utc(&format!("{d}T03:45:00Z"));
        let of_day = |open| (0..25).map(move |i| bar(open + Duration::minutes(15 * i), i.into()));
        days.iter().map(open).flat_map(of_day).collect()
    }

    /// Four trading days, Monday to Thursday.
    const WEEK: [&str; 4] = ["2026-12-14", "2026-12-15", "2026-12-16", "2026-12-17"];

    /// A broker holding `bars`, giving `per_page` a request, as Nuvama does:
    /// a page that starts at the day's open is continued the day before.
    #[derive(Default)]
    struct Fake {
        bars: Mutex<Vec<Candle>>,
        per_page: usize,
        asked: Mutex<Vec<(Timeframe, DateTime<Utc>)>>,
        /// Errors for the next requests; `None` lets one through.
        errors: Mutex<Vec<Option<BrokerError>>>,
        /// Unreadable bars in the next page.
        unreadable: Mutex<usize>,
        logged_out: Mutex<bool>,
    }

    impl Fake {
        fn new(bars: Vec<Candle>, per_page: usize) -> Arc<Self> {
            Arc::new(Self {
                bars: Mutex::new(bars),
                per_page,
                ..Self::default()
            })
        }

        /// How many requests came since the last call.
        fn requests(&self) -> usize {
            std::mem::take(&mut *self.asked.lock().unwrap()).len()
        }

        fn fail(&self, errors: Vec<Option<BrokerError>>) {
            *self.errors.lock().unwrap() = errors;
        }
    }

    #[async_trait]
    impl HistorySource for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }

        fn ready(&self) -> BrokerResult<()> {
            match *self.logged_out.lock().unwrap() {
                true => Err(BrokerError::Unauthorized),
                false => Ok(()),
            }
        }

        async fn fetch_candles(
            &self,
            _: &InstrumentKey,
            tf: Timeframe,
            from: DateTime<Utc>,
            to: DateTime<Utc>,
        ) -> BrokerResult<CandlePage> {
            self.asked.lock().unwrap().push((tf, to));
            // The answer takes a moment.
            tokio::task::yield_now().await;
            let mut errors = self.errors.lock().unwrap();
            if !errors.is_empty()
                && let Some(e) = errors.remove(0)
            {
                return Err(e);
            }
            let mut page = self.bars.lock().unwrap().clone();
            page.retain(|c| from <= c.time && c.time < to);
            let page = page.split_off(page.len().saturating_sub(self.per_page));
            let older = page.first().map(|c| {
                let midnight = day_start(tf, ist_date(c.time));
                let early = c.time <= midnight + Duration::minutes(9 * 60 + 15);
                if early { midnight } else { c.time }
            });
            Ok(CandlePage {
                candles: page,
                older,
                unreadable: std::mem::take(&mut *self.unreadable.lock().unwrap()),
            })
        }
    }

    fn service(source: Arc<Fake>) -> History {
        History {
            pace: Wait::ZERO,
            backoff: Wait::from_millis(1),
            ..History::new(source, Arc::new(MarketHours::new(Calendar::nse())))
        }
    }

    /// For tests that need no history.
    pub(crate) fn nothing() -> History {
        service(Fake::new(vec![], 1))
    }

    /// Friday 18 December 2026, 08:00 IST: today has no candles yet.
    fn friday() -> DateTime<Utc> {
        utc("2026-12-18T02:30:00Z")
    }

    /// Quarter hours from `start` to `end`.
    async fn quarter_hours(
        h: &History,
        start: Option<&str>,
        end: &str,
    ) -> Result<Page, Arc<BrokerError>> {
        h.candles(&infy(), QUARTER, start.map(day), day(end), friday())
            .await
    }

    async fn page(h: &History, i: Interval, end: &str) -> Page {
        let page = h.candles(&infy(), i, None, day(end), friday()).await;
        page.unwrap()
    }

    fn ist_times(candles: &[Candle]) -> Vec<String> {
        let time = |c: &Candle| c.time.with_timezone(&ist()).format("%H:%M").to_string();
        candles.iter().map(time).collect()
    }

    #[test]
    fn intervals_are_openalgos_and_any_minutes() {
        let parse = |s: &str| Interval::try_from(s.to_owned());
        assert_eq!(parse("1m"), Ok(Interval::Minutes(1)));
        assert_eq!(parse("75m"), Ok(Interval::Minutes(75)));
        assert_eq!(parse("1h"), Ok(Interval::Minutes(60)));
        assert_eq!(parse("D"), Ok(Interval::Day));
        for bad in ["", "m", "h", "5", "5s", "-5m", "99999999999m"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_interval_is_built_from_the_largest_candles_that_divide_it() {
        let source = |n| Interval::Minutes(n).source();
        for n in [15, 60, 75, 375, 390] {
            assert_eq!(source(n), M15, "{n}");
        }
        for n in [5, 10, 25, 125] {
            assert_eq!(source(n), Timeframe::Minute5, "{n}");
        }
        for n in [1, 3, 7, 61] {
            assert_eq!(source(n), M1, "{n}");
        }
        assert_eq!(Interval::Day.source(), Timeframe::Day1);
    }

    #[tokio::test]
    async fn an_hour_starts_at_the_open() {
        let h = service(Fake::new(quarters(&WEEK[3..]), 1500));
        let page = page(&h, Interval::Minutes(60), "2026-12-17").await;
        let times = [
            "09:15", "10:15", "11:15", "12:15", "13:15", "14:15", "15:15",
        ];
        assert_eq!(ist_times(&page.candles), times);
        assert_eq!(
            (page.candles[0].close, page.candles[0].volume),
            (dec!(3), 40)
        );
        assert_eq!(page.candles[6].volume, 10, "the last one is short");
    }

    #[tokio::test]
    async fn older_leads_back_to_the_first_candle_and_then_ends() {
        let all = quarters(&WEEK);
        // 30 and 60 cut days partway; 25 and 50 do not.
        for per_page in [25, 30, 50, 60, 1500] {
            let h = service(Fake::new(all.clone(), per_page));
            let (mut read, mut end) = (vec![], Some(day("2026-12-18")));
            while let Some(last) = end {
                let page = page(&h, QUARTER, &last.to_string()).await;
                assert_eq!(page.candles.len() % 25, 0, "{per_page}: whole days");
                assert!(page.older.is_none_or(|older| older < last), "{per_page}");
                read.splice(0..0, page.candles);
                end = page.older;
            }
            assert_eq!(read, all, "{per_page}: none lost, none twice");
        }
    }

    #[tokio::test]
    async fn a_history_that_starts_partway_through_a_day_keeps_that_day() {
        // A share listed at 10:00 on a Wednesday.
        let bars = quarters(&WEEK[2..]).split_off(3);
        let h = service(Fake::new(bars.clone(), 1500));
        let newest = page(&h, QUARTER, "2026-12-18").await;
        assert_eq!(newest.candles, bars[22..], "left for the next page");
        assert_eq!(newest.older, Some(day("2026-12-16")));
        let first = page(&h, QUARTER, "2026-12-16").await;
        assert_eq!(first.candles, bars[..22]);
        let before = page(&h, QUARTER, "2026-12-15").await;
        assert_eq!(before, Page::default());
    }

    #[tokio::test]
    async fn the_newest_page_is_read_each_time_and_older_ones_once_a_day() {
        let source = Fake::new(quarters(&WEEK), 1500);
        let h = service(source.clone());
        for _ in 0..2 {
            // A later end is still today.
            page(&h, QUARTER, "2026-12-18").await;
            page(&h, QUARTER, "2027-06-01").await;
        }
        assert_eq!(source.requests(), 4);
        let older = page(&h, QUARTER, "2026-12-16").await;
        assert_eq!(page(&h, QUARTER, "2026-12-16").await, older);
        // The same page serves an hour too, but not another instrument.
        page(&h, Interval::Minutes(60), "2026-12-16").await;
        assert_eq!(source.requests(), 1);
        let tcs = InstrumentKey::new(Exchange::Nse, "TCS");
        let other = h.candles(&tcs, QUARTER, None, day("2026-12-16"), friday());
        other.await.unwrap();
        assert_eq!(source.requests(), 1);

        // After midnight IST, 18 December is an older page too.
        let saturday = utc("2026-12-18T18:30:00Z");
        for end in ["2026-12-16", "2026-12-18", "2026-12-18"] {
            let read = h.candles(&infy(), QUARTER, None, day(end), saturday).await;
            read.unwrap();
        }
        assert_eq!(source.requests(), 2);
    }

    #[tokio::test]
    async fn charts_asking_at_once_share_one_request() {
        let source = Fake::new(quarters(&WEEK), 1500);
        let h = service(source.clone());
        let both = || {
            let (a, b) = (
                page(&h, QUARTER, "2026-12-18"),
                page(&h, QUARTER, "2026-12-18"),
            );
            async { tokio::join!(a, b) }
        };
        let (a, b) = both().await;
        assert_eq!((a.candles.len(), &a), (100, &b));
        assert_eq!(source.requests(), 1);
        both().await;
        assert_eq!(source.requests(), 1, "a later one reads it again");
    }

    #[tokio::test]
    async fn a_reader_that_leaves_does_not_stop_the_others() {
        let source = Fake::new(quarters(&WEEK), 1500);
        let h = service(source.clone());
        let mut gone = Box::pin(page(&h, QUARTER, "2026-12-16"));
        let mut stays = Box::pin(page(&h, QUARTER, "2026-12-16"));
        // The first has asked and never reads the answer; the second waits.
        for reader in [&mut gone, &mut stays] {
            let waits = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(reader.as_mut().poll(cx).is_pending())
            });
            assert!(waits.await);
        }
        drop(gone);
        assert_eq!(stays.await.candles.len(), 75);
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_and_is_asked_again() {
        let source = Fake::new(quarters(&WEEK), 1500);
        let h = service(source.clone());
        for end in ["2026-12-18", "2026-12-16"] {
            source.fail(vec![Some(BrokerError::Rejected("try later".into()))]);
            let refused = quarter_hours(&h, None, end).await;
            assert!(matches!(&*refused.unwrap_err(), BrokerError::Rejected(_)));
            assert!(!page(&h, QUARTER, end).await.candles.is_empty());
        }
    }

    #[tokio::test]
    async fn a_page_with_an_unreadable_candle_is_asked_again() {
        let source = Fake::new(quarters(&WEEK), 1500);
        let h = service(source.clone());
        *source.unreadable.lock().unwrap() = 1;
        // What could be read is shown.
        let holed = page(&h, QUARTER, "2026-12-16").await;
        assert_eq!((holed.candles.len(), source.requests()), (75, 1));
        page(&h, QUARTER, "2026-12-16").await;
        assert_eq!(source.requests(), 1, "the page with a hole was kept");
        page(&h, QUARTER, "2026-12-16").await;
        assert_eq!(source.requests(), 0, "the whole one is kept");
    }

    #[tokio::test]
    async fn a_kept_page_needs_a_login_too() {
        let source = Fake::new(quarters(&WEEK), 1500);
        let st = engine(source.clone());
        let q = "symbol=INFY&exchange=NSE&interval=15m&end_date=2026-12-16";
        let (status, kept) = get(st.clone(), "k", q).await;
        assert_eq!((status, source.requests()), (StatusCode::OK, 1));

        *source.logged_out.lock().unwrap() = true;
        let (status, body) = get(st.clone(), "k", q).await;
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::CONFLICT, &json!("not_logged_in"))
        );

        // Past candles are the same for every login.
        *source.logged_out.lock().unwrap() = false;
        assert_eq!(get(st, "k", q).await, (StatusCode::OK, kept));
        assert_eq!(source.requests(), 0);
    }

    #[tokio::test]
    async fn a_429_is_tried_again_but_not_forever() {
        let limited = |n| (0..n).map(|_| Some(BrokerError::RateLimited)).collect();
        let source = Fake::new(quarters(&WEEK), 1500);
        let h = service(source.clone());
        source.fail(limited(4));
        assert_eq!(page(&h, QUARTER, "2026-12-18").await.candles.len(), 100);
        assert_eq!(source.requests(), 5);
        source.fail(limited(9));
        let refused = quarter_hours(&h, None, "2026-12-18").await;
        assert!(matches!(&*refused.unwrap_err(), BrokerError::RateLimited));
        assert_eq!(source.requests(), 5);
    }

    #[tokio::test]
    async fn bars_before_the_open_are_dropped() {
        // Muhurat trading on 8 November 2026 opened at 14:20 IST; Nuvama has
        // minutes from 14:05, and quarter hours by the clock.
        let open = utc("2026-11-08T08:50:00Z");
        let at = |m| bar(open + Duration::minutes(m), dec!(105));
        let sunday = |bars, n| async move {
            let h = service(Fake::new(bars, 1500));
            let page = page(&h, Interval::Minutes(n), "2026-11-08").await;
            ist_times(&page.candles)
        };
        let minutes = vec![at(-15), at(-1), at(0), at(1)];
        assert_eq!(sunday(minutes, 1).await, ["14:20", "14:21"]);
        let quarters: Vec<_> = (-2..5).map(|i| at(15 * i - 5)).collect();
        // The bar with the open in it starts the day's first candle.
        assert_eq!(sunday(quarters, 30).await, ["14:15", "14:45", "15:15"]);
    }

    #[tokio::test]
    async fn a_start_date_takes_as_many_pages_as_it_needs() {
        let source = Fake::new(quarters(&WEEK), 30);
        let h = service(source.clone());
        let read = async |start: &str, end: &str| {
            let page = quarter_hours(&h, Some(start), end).await.unwrap();
            let mut days: Vec<_> = page.candles.iter().map(|c| ist_date(c.time)).collect();
            days.dedup();
            let days: Vec<_> = days.iter().map(|d| d.to_string()).collect();
            (days, page.older)
        };
        let (days, older) = read("2026-12-15", "2026-12-17").await;
        assert_eq!(days, WEEK[1..]);
        assert_eq!(older, Some(day("2026-12-14")));
        // Further back than the broker goes.
        let (days, older) = read("2026-01-01", "2026-12-15").await;
        assert_eq!(
            (days.as_slice(), older),
            (&WEEK.map(str::to_owned)[..2], None)
        );
        // A page that holds more than was asked for.
        let h = service(Fake::new(quarters(&WEEK), 1500));
        let page = quarter_hours(&h, Some("2026-12-17"), "2026-12-17");
        let page = page.await.unwrap();
        assert_eq!(
            (page.candles.len(), page.older),
            (25, Some(day("2026-12-16")))
        );
    }

    #[tokio::test]
    async fn daily_pages_lead_back_by_the_day() {
        let days = ["2024-12-31", "2025-01-01", "2026-12-17"];
        let bars = days.map(|d| bar(utc(&format!("{d}T00:00:00Z")), dec!(1)));
        let h = service(Fake::new(bars.to_vec(), 2));
        let newest = page(&h, Interval::Day, "2026-12-18").await;
        assert_eq!(newest.candles, bars[1..]);
        assert_eq!(newest.older, Some(day("2024-12-31")));
        let first = page(&h, Interval::Day, "2024-12-31").await;
        assert_eq!(first.candles, bars[..1]);
    }

    async fn get(st: Shared, key: &str, query: &str) -> (StatusCode, serde_json::Value) {
        let uri = format!("/api/v1/history?{query}").parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", key.parse().unwrap());
        let answer = get_history(State(st), headers, Query::try_from_uri(&uri))
            .await
            .into_response();
        let status = answer.status();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// An engine that lists INFY.
    fn engine(source: Arc<Fake>) -> Shared {
        Arc::new(crate::AppState {
            symbols: listed(["INFY".to_owned()]),
            history: service(source),
            ..crate::tests::state("k")
        })
    }

    #[tokio::test]
    async fn the_endpoint_answers_a_page() {
        let bars = vec![
            bar(utc("2026-11-23T00:00:00Z"), dec!(1500.50)),
            bar(utc("2026-11-24T00:00:00Z"), dec!(1510)),
        ];
        let st = engine(Fake::new(bars, 1));
        let q = "symbol=infy&exchange=NSE&interval=D&end_date=2026-11-23";
        let (status, body) = get(st, "k", q).await;
        let expected = json!({
            "status": "success",
            "data": [{
                "timestamp": 1795392000, "open": "100", "high": "110",
                "low": "90", "close": "1500.50", "volume": 10,
            }],
            "older": "2026-11-22",
        });
        assert_eq!((status, body), (StatusCode::OK, expected));
    }

    #[tokio::test]
    async fn the_endpoint_checks_its_request() {
        let st = engine(Fake::new(vec![], 1));
        let code = async |key: &str, q: &str| {
            let (status, body) = get(st.clone(), key, q).await;
            (status.as_u16(), body["code"].as_str().unwrap().to_owned())
        };
        let infy = "symbol=INFY&exchange=NSE&interval=1m";
        assert_eq!(code("bad", infy).await, (401, "invalid_api_key".into()));
        // A contract that has expired is no longer listed.
        let expired = "symbol=NIFTY24NOV26FUT&exchange=NFO&interval=D";
        assert_eq!(code("k", expired).await, (400, "unknown_symbol".into()));
        for bad in [
            "symbol=INFY&exchange=NSE",
            "symbol=INFY&exchange=NSE&interval=0m",
            "symbol=INFY&exchange=NSE&interval=+5m",
            "symbol=INFY&exchange=NSE&interval=376m",
            "symbol=INFY&exchange=NSE&interval=W",
            "symbol=INFY&exchange=NOPE&interval=1m",
            "symbol=INFY&exchange=NSE&interval=D&start_date=18-12-2026",
            "symbol=INFY&exchange=NSE&interval=D&start_date=2026-12-18&end_date=2026-12-17",
        ] {
            assert_eq!(
                code("k", bad).await,
                (400, "invalid_request".into()),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn without_history_the_endpoint_says_why() {
        let source = Fake::new(quarters(&WEEK), 30);
        let st = engine(source.clone());
        let q = "symbol=INFY&exchange=NSE&interval=15m&start_date=2026-12-14&end_date=2026-12-17";
        let network = || BrokerError::Network("no answer".into());
        for (errors, status, code) in [
            (vec![Some(BrokerError::Unauthorized)], 409, "not_logged_in"),
            // Logged out between two pages: half a history would look whole.
            (
                vec![None, Some(BrokerError::Unauthorized)],
                409,
                "not_logged_in",
            ),
            (vec![None, Some(network())], 502, "broker_unavailable"),
            (
                vec![Some(BrokerError::Rejected("E1".into()))],
                502,
                "broker_unavailable",
            ),
            (
                vec![Some(BrokerError::Decode("bad".into()))],
                502,
                "broker_unavailable",
            ),
        ] {
            source.fail(errors);
            let st = engine(source.clone());
            let (got, body) = get(st, "k", q).await;
            assert_eq!((got.as_u16(), &body["code"]), (status, &json!(code)));
            assert!(body.get("data").is_none());
        }
        let (got, body) = get(st, "k", q).await;
        assert_eq!(
            (got, body["data"].as_array().unwrap().len()),
            (StatusCode::OK, 100)
        );
    }
}

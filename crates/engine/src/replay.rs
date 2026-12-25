//! Replay and `/api/v1/replay` (docs/SPEC.md, Feed bus, candles and replay,
//! Replay mode).
//!
//! One replay runs at a time. It has a feed bus, a candle builder and a
//! paper broker of its own, all dropped when it stops, so nothing it plays
//! reaches the live bus, the store or today's paper book. While it runs the
//! OMS sends every order to that paper broker, and history for its
//! instrument ends at the minute being played.

use crate::live::{Live, Replayed};
use crate::{Shared, authorized, error, unauthorized};
use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use chrono::{DateTime, NaiveDate, Utc};
use prism_core::{Candle, Exchange, InstrumentKey, Tick, Timeframe};
use prism_feed::{
    CandleBuilder, FeedBus, MarketHours, Playback, ReplayPrices, TICK_GAP, TICKS_PER_CANDLE,
};
use prism_oms::{Oms, PaperBroker, PaperHours, ReplayDay, ReplayRoute};
use prism_store::{CandleStore, StoreError, StoreResult};
use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

/// How many times faster than the market: 1, 5, 20 or 60.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "u32")]
pub struct Speed(u32);

impl Default for Speed {
    fn default() -> Self {
        Self(1)
    }
}

impl TryFrom<u32> for Speed {
    type Error = String;

    fn try_from(n: u32) -> Result<Self, String> {
        if [1, 5, 20, 60].contains(&n) {
            Ok(Self(n))
        } else {
            Err(format!("unknown speed {n}: use 1, 5, 20 or 60"))
        }
    }
}

impl Speed {
    fn gap(self) -> Duration {
        TICK_GAP.to_std().expect("the gap is positive") / self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("no replay is running")]
    NotRunning,
    #[error("no stored 1m candles for {0}: open its chart first")]
    NoCandles(InstrumentKey),
    #[error("no stored 1m candles for {0} on {1}")]
    NoCandlesOn(InstrumentKey, NaiveDate),
    #[error("an order is still waiting for its broker's answer: try again shortly")]
    OrderPending,
    #[error("stored candles could not be read")]
    Store(#[from] StoreError),
}

/// What a chart may show of the replayed day.
pub struct Shown {
    pub date: NaiveDate,
    /// 1m candles played so far, the one still forming included.
    pub minutes: Vec<Candle>,
}

pub struct Replay {
    store: Arc<dyn CandleStore>,
    hours: Arc<MarketHours>,
    paper_hours: PaperHours,
    app: Live,
    running: Mutex<Option<Running>>,
}

struct Running {
    run: Arc<Run>,
    paper: Arc<PaperBroker>,
    /// Wakes the clock after a change. Dropping it ends the clock.
    wake: watch::Sender<()>,
}

/// One replay of one session.
struct Run {
    instrument: InstrumentKey,
    date: NaiveDate,
    bus: Arc<FeedBus>,
    app: Replayed,
    play: Mutex<Play>,
}

struct Play {
    playback: Playback,
    playing: bool,
    speed: Speed,
    builder: CandleBuilder,
    /// Finished minutes.
    built: Vec<Candle>,
    last: Option<Tick>,
}

impl Run {
    fn play(&self) -> MutexGuard<'_, Play> {
        self.play.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Publishes a tick. The lock on `play` keeps ticks in order.
    fn publish(&self, play: &mut Play, tick: Tick) {
        // Replayed ticks arrive when they say they do.
        if let Some(candle) = play.builder.push(&tick, tick.time) {
            self.app.candle(&candle);
            play.built.push(candle);
        }
        self.app.tick(&tick);
        play.last = Some(tick.clone());
        self.bus.publish(tick);
    }

    /// Finishes the last minute once all of it has played: no tick follows.
    fn finish(&self, play: &mut Play) {
        if play.playback.is_finished()
            && let Some(last) = &play.last
        {
            let over = last.time + chrono::Duration::minutes(2);
            for (_, candle) in play.builder.take_finished(over) {
                self.app.candle(&candle);
                play.built.push(candle);
            }
        }
    }

    /// The gap to the next tick, or `None` while there is none to wait for.
    fn gap(&self) -> Option<Duration> {
        let play = self.play();
        (play.playing && !play.playback.is_finished()).then(|| play.speed.gap())
    }

    /// Plays the next tick, unless it was paused a moment ago.
    fn tick(&self) {
        let mut play = self.play();
        if play.playing
            && let Some(tick) = play.playback.next_tick()
        {
            self.publish(&mut play, tick);
            self.finish(&mut play);
        }
    }

    /// Pauses, and plays to the next candle's close.
    fn step(&self) {
        let mut play = self.play();
        play.playing = false;
        for tick in play.playback.step() {
            self.publish(&mut play, tick);
        }
        self.finish(&mut play);
    }

    fn status(&self) -> serde_json::Value {
        let play = self.play();
        let state = match (play.playback.is_finished(), play.playing) {
            (true, _) => "finished",
            (false, true) => "playing",
            (false, false) => "paused",
        };
        json!({
            "state": state,
            "symbol": self.instrument.symbol,
            "exchange": self.instrument.exchange,
            "date": self.date,
            "speed": play.speed.0,
            "timestamp": play.last.as_ref().map(|t| t.time.timestamp()),
            "ltp": play.last.as_ref().map(|t| t.ltp),
            "candles": play.playback.candles(),
            "candles_played": play.playback.candles_played(),
        })
    }
}

/// Plays ticks until the replay stops. The first goes out at once.
async fn clock(run: Arc<Run>, mut wake: watch::Receiver<()>) {
    let mut due = Instant::now();
    loop {
        let gap = run.gap();
        let changed = tokio::select! {
            biased;
            changed = wake.changed() => changed,
            () = sleep_until(due), if gap.is_some() => {
                run.tick();
                due += gap.unwrap_or_default();
                continue;
            }
        };
        if changed.is_err() {
            return;
        }
        // Resumed, or at another speed: a full gap from now.
        due = Instant::now() + run.gap().unwrap_or_default();
    }
}

impl Replay {
    pub fn new(
        store: Arc<dyn CandleStore>,
        hours: Arc<MarketHours>,
        paper_hours: PaperHours,
        app: Live,
    ) -> Self {
        Self {
            store,
            hours,
            paper_hours,
            app,
            running: Mutex::default(),
        }
    }

    fn running(&self) -> MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The days `key` can be replayed on, oldest first: a session by the
    /// calendar, with stored 1m candles.
    async fn sessions(&self, key: &InstrumentKey) -> StoreResult<Vec<NaiveDate>> {
        let mut dates = self.store.candle_dates(key, Timeframe::Minute1).await?;
        dates.retain(|d| self.hours.session_on(key, *d).is_some());
        Ok(dates)
    }

    /// Plays `date`'s session, or the newest stored one, from its open. A
    /// replay already running is stopped first, with its paper book.
    pub async fn start(
        &self,
        oms: &Oms,
        key: InstrumentKey,
        date: Option<NaiveDate>,
        speed: Speed,
    ) -> Result<(), ReplayError> {
        let date = match date {
            Some(date) => date,
            None => {
                let newest = self.sessions(&key).await?.pop();
                newest.ok_or_else(|| ReplayError::NoCandles(key.clone()))?
            }
        };
        let Some((open, close)) = self.hours.session_on(&key, date) else {
            return Err(ReplayError::NoCandlesOn(key, date));
        };
        let stored = self.store.candles(&key, Timeframe::Minute1, open, close);
        let minutes = stored.await?;
        if minutes.is_empty() {
            return Err(ReplayError::NoCandlesOn(key, date));
        }

        let bus = Arc::new(FeedBus::default());
        let day = ReplayDay {
            open,
            close,
            ticks: (minutes.len() * TICKS_PER_CANDLE) as u64,
        };
        let paper = PaperBroker::for_replay(bus.clone(), self.paper_hours.clone(), day);
        let prices = Arc::new(ReplayPrices(bus.clone()));
        let run = Arc::new(Run {
            instrument: key.clone(),
            date,
            bus,
            app: self.app.replayed(key.clone()),
            play: Mutex::new(Play {
                playback: Playback::new(key.clone(), minutes),
                playing: true,
                speed,
                builder: CandleBuilder::new(self.hours.clone()),
                built: Vec::new(),
                last: None,
            }),
        });
        let (wake, woken) = watch::channel(());
        // An order already on its way to the usual broker gets its answer first.
        let quiet = oms.quiesce().await.ok_or(ReplayError::OrderPending)?;
        // Held over both, so two starts at once leave one replay.
        let mut running = self.running();
        let route = ReplayRoute {
            broker: paper.clone(),
            prices,
            instrument: key.clone(),
        };
        oms.start_replay(&quiet, route);
        run.app.start();
        tokio::spawn(clock(run.clone(), woken));
        *running = Some(Running { run, paper, wake });
        tracing::info!(instrument = %key, %date, speed = speed.0, "replay started");
        Ok(())
    }

    /// Ends the replay: its paper book is gone and orders go where they
    /// went before.
    pub fn stop(&self, oms: &Oms) -> Result<(), ReplayError> {
        let mut running = self.running();
        let ended = running.take().ok_or(ReplayError::NotRunning)?;
        oms.end_replay();
        ended.run.app.end();
        tracing::info!(instrument = %ended.run.instrument, "replay stopped");
        Ok(())
    }

    fn change(&self, change: impl FnOnce(&Run)) -> Result<(), ReplayError> {
        let running = self.running();
        let r = running.as_ref().ok_or(ReplayError::NotRunning)?;
        change(&r.run);
        r.wake.send_replace(());
        Ok(())
    }

    /// Pauses, and plays to the next candle's close. Returns once paper has
    /// filled what the candle reached.
    pub async fn step(&self) -> Result<(), ReplayError> {
        let (paper, played) = {
            let running = self.running();
            let r = running.as_ref().ok_or(ReplayError::NotRunning)?;
            r.run.step();
            r.wake.send_replace(());
            (r.paper.clone(), r.run.bus.published())
        };
        paper.caught_up(played).await;
        Ok(())
    }

    /// The replay without its progress, which changes with every tick.
    pub fn summary(&self) -> serde_json::Value {
        let running = self.running();
        let Some(run) = running.as_ref().map(|r| &r.run) else {
            return json!({ "state": "off" });
        };
        let status = run.status();
        json!({
            "state": status["state"],
            "instrument": run.instrument,
            "date": status["date"],
            "speed": status["speed"],
        })
    }

    fn status(&self) -> serde_json::Value {
        match self.running().as_ref() {
            Some(r) => r.run.status(),
            None => json!({ "state": "off" }),
        }
    }

    /// What has been played, if `key` is being replayed.
    pub fn shown(&self, key: &InstrumentKey) -> Option<Shown> {
        let running = self.running();
        let run = &running.as_ref()?.run;
        if run.instrument != *key {
            return None;
        }
        let play = run.play();
        let mut minutes = play.built.clone();
        minutes.extend(play.builder.current(key));
        Some(Shown {
            date: run.date,
            minutes,
        })
    }
}

/// The body of `POST /api/v1/replay`.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Action {
    Start {
        symbol: String,
        exchange: Exchange,
        /// An IST day; the newest stored one if left out.
        date: Option<NaiveDate>,
        #[serde(default)]
        speed: Speed,
    },
    /// Carries on after a pause or a step.
    Play,
    Pause,
    Step,
    Speed {
        speed: Speed,
    },
    Stop,
}

type Answer = (StatusCode, Json<serde_json::Value>);

fn refused(e: &ReplayError) -> Answer {
    let (status, code) = match e {
        ReplayError::NotRunning => (StatusCode::CONFLICT, "no_replay"),
        ReplayError::NoCandles(_) | ReplayError::NoCandlesOn(..) => {
            (StatusCode::NOT_FOUND, "no_candles")
        }
        ReplayError::OrderPending => (StatusCode::BAD_GATEWAY, "broker_unavailable"),
        ReplayError::Store(cause) => {
            tracing::error!(error = %cause, "stored candles could not be read");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    };
    error(status, code, e)
}

fn success(data: serde_json::Value) -> Answer {
    (
        StatusCode::OK,
        Json(json!({ "status": "success", "data": data })),
    )
}

fn instrument(exchange: Exchange, symbol: &str) -> InstrumentKey {
    InstrumentKey::new(exchange, symbol.trim().to_uppercase())
}

pub async fn control(
    State(st): State<Shared>,
    headers: HeaderMap,
    body: Result<Json<Action>, JsonRejection>,
) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    let action = match body {
        Ok(Json(action)) => action,
        Err(e) => return error(StatusCode::BAD_REQUEST, "invalid_request", e.body_text()),
    };
    let done = match action {
        Action::Start {
            symbol,
            exchange,
            date,
            speed,
        } => {
            let key = instrument(exchange, &symbol);
            st.replay.start(&st.oms, key, date, speed).await
        }
        Action::Play => st.replay.change(|s| s.play().playing = true),
        Action::Pause => st.replay.change(|s| s.play().playing = false),
        Action::Step => st.replay.step().await,
        Action::Speed { speed } => st.replay.change(|s| s.play().speed = speed),
        Action::Stop => st.replay.stop(&st.oms),
    };
    match done {
        Ok(()) => success(st.replay.status()),
        Err(e) => refused(&e),
    }
}

/// `GET /api/v1/replay?symbol=…&exchange=…`.
#[derive(Deserialize)]
pub struct StatusQuery {
    symbol: Option<String>,
    exchange: Option<Exchange>,
}

/// How the replay stands. With an instrument, also the days it can be
/// replayed on and whether its market is open: replay is the app's default
/// when it is not.
pub async fn progress(
    State(st): State<Shared>,
    headers: HeaderMap,
    q: Result<Query<StatusQuery>, QueryRejection>,
) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    let invalid = |msg: String| error(StatusCode::BAD_REQUEST, "invalid_request", msg);
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => return invalid(e.body_text()),
    };
    let mut data = st.replay.status();
    match (q.symbol, q.exchange) {
        (None, None) => {}
        (Some(symbol), Some(exchange)) => {
            let key = instrument(exchange, &symbol);
            match st.replay.sessions(&key).await {
                Ok(dates) => data["sessions"] = json!(dates),
                Err(e) => return refused(&e.into()),
            }
            data["market_open"] = json!(st.replay.is_open(&key, Utc::now()));
        }
        _ => return invalid("give both symbol and exchange, or neither".into()),
    }
    success(data)
}

impl Replay {
    fn is_open(&self, key: &InstrumentKey, now: DateTime<Utc>) -> bool {
        self.hours.in_session(key, now)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::live::tests::{account, heard, tick, ticks};
    use prism_broker::BrokerError;
    use prism_calendar::Calendar;
    use prism_core::{OrderRequest, OrderStatus, OrderType, Product, Side, Validity};
    use prism_oms::{OmsError, PAPER_ID, REPLAY_ID, RiskError, RiskLimits};
    use prism_store::Store;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use tokio::time::sleep;

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    /// `n` minutes from 09:15 IST: the first runs 100, 99, 104, 103, each
    /// later one ten higher.
    fn minutes(date: NaiveDate, n: u32) -> Vec<Candle> {
        let open = date.and_hms_opt(3, 45, 0).unwrap().and_utc();
        (0..n)
            .map(|i| {
                let up = Decimal::from(10 * i);
                Candle {
                    time: open + chrono::Duration::minutes(i.into()),
                    open: dec!(100) + up,
                    high: dec!(104) + up,
                    low: dec!(99) + up,
                    close: dec!(103) + up,
                    volume: 50 + u64::from(i),
                }
            })
            .collect()
    }

    pub(crate) fn nothing() -> Replay {
        on(&Store::open_in_memory().unwrap())
    }

    pub(crate) fn on(store: &Store) -> Replay {
        heard_by(store, Live::new(Arc::default()))
    }

    fn heard_by(store: &Store, app: Live) -> Replay {
        let hours = Arc::new(MarketHours::new(Calendar::nse()));
        let paper_hours = PaperHours::new(hours.clone(), |_| None);
        Replay::new(Arc::new(store.clone()), hours, paper_hours, app)
    }

    /// Paper on Thursday 24 December 2026 at 11:00 IST, with no feed.
    pub(crate) fn paper() -> Arc<PaperBroker> {
        let hours = Arc::new(MarketHours::new(Calendar::nse()));
        let now = day(24).and_hms_opt(5, 30, 0).unwrap().and_utc();
        PaperBroker::detached(PaperHours::new(hours, |_| None), now)
    }

    /// Tue 22 and Wed 23 Dec 2026, and Fri 25 Dec, a holiday.
    pub(crate) async fn stored() -> Replay {
        stored_for(Live::new(Arc::default())).await
    }

    async fn stored_for(app: Live) -> Replay {
        let store = Store::open_in_memory().unwrap();
        for (d, n) in [(22, 2), (23, 3), (25, 1)] {
            store
                .upsert_candles(&infy(), Timeframe::Minute1, &minutes(day(d), n))
                .await
                .unwrap();
        }
        heard_by(&store, app)
    }

    fn oms() -> Oms {
        Oms::new(paper(), RiskLimits::default())
    }

    fn order(symbol: &str, order_type: OrderType) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, symbol),
            side: Side::Buy,
            quantity: 5,
            order_type,
            product: Product::Mis,
            price: (order_type == OrderType::Limit).then_some(dec!(101)),
            trigger_price: None,
            validity: Validity::Day,
            strategy: None,
        }
    }

    fn price(r: &Replay) -> serde_json::Value {
        r.status()["ltp"].clone()
    }

    #[tokio::test(start_paused = true)]
    async fn it_plays_at_the_chosen_speed_pauses_and_steps() {
        let (r, oms) = (stored().await, oms());
        r.start(&oms, infy(), None, Speed(1)).await.unwrap();
        // The newest day that was a session.
        assert_eq!(r.status()["date"], "2026-12-23");
        sleep(Duration::from_millis(1)).await;
        assert_eq!(price(&r), "100");
        sleep(Duration::from_secs(14)).await;
        assert_eq!(price(&r), "100");
        sleep(Duration::from_secs(1)).await;
        assert_eq!(price(&r), "99");

        // 60×: every 250 ms.
        r.change(|s| s.play().speed = Speed(60)).unwrap();
        sleep(Duration::from_millis(251)).await;
        assert_eq!(price(&r), "104");

        r.change(|s| s.play().playing = false).unwrap();
        sleep(Duration::from_secs(3600)).await;
        assert_eq!(
            (price(&r), r.status()["state"].clone()),
            (json!("104"), json!("paused"))
        );
        // The rest of the first candle, then all of the second.
        r.step().await.unwrap();
        assert_eq!(price(&r), "103");
        r.step().await.unwrap();
        assert_eq!(price(&r), "113");
        assert_eq!(r.status()["candles_played"], 2);

        r.change(|s| s.play().playing = true).unwrap();
        sleep(Duration::from_millis(251)).await;
        assert_eq!(price(&r), "120");
        sleep(Duration::from_secs(1)).await;
        assert_eq!(r.status()["state"], "finished");
        assert_eq!(r.shown(&infy()).unwrap().minutes, minutes(day(23), 3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_replaces_the_live_prices_of_its_symbol() {
        let bus = Arc::new(FeedBus::default());
        let app = Live::new(bus.clone());
        let mut feeds = app.subscribe();
        let live = |symbol, ltp| {
            bus.publish(tick(symbol, ltp));
            app.tick(&tick(symbol, ltp));
        };
        let (r, oms) = (stored_for(app.clone()).await, oms());
        live("INFY", dec!(1500));
        r.start(&oms, infy(), Some(day(23)), Speed(1))
            .await
            .unwrap();
        sleep(Duration::from_millis(1)).await;
        live("INFY", dec!(1501));
        app.candle(&infy(), &minutes(day(24), 1)[0]);
        live("TCS", dec!(3000));
        let infy_at = |ltp| heard("INFY", ltp, true);
        assert_eq!(
            ticks(&mut feeds),
            [
                heard("INFY", "1500", false),
                infy_at("100"),
                heard("TCS", "3000", false)
            ]
        );
        r.step().await.unwrap();
        r.step().await.unwrap();
        let played = ["99", "104", "103", "110", "109", "114", "113"].map(infy_at);
        assert_eq!(ticks(&mut feeds), played);
        let candle = |i: usize| {
            json!({
                "type": "candle",
                "instrument": infy(),
                "replay": true,
                "candle": crate::history::row(&minutes(day(23), 3)[i]),
            })
        };
        assert_eq!(account(&mut feeds), [candle(0)]);
        // The last minute has no later tick to finish it.
        r.step().await.unwrap();
        assert_eq!(account(&mut feeds), [candle(1), candle(2)]);
        assert_eq!(r.shown(&infy()).unwrap().minutes, minutes(day(23), 3));
        ticks(&mut feeds);

        r.stop(&oms).unwrap();
        live("INFY", dec!(1502));
        assert_eq!(
            ticks(&mut feeds),
            [heard("INFY", "1501", false), heard("INFY", "1502", false)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_of_another_symbol_gives_the_first_its_live_price_back() {
        let bus = Arc::new(FeedBus::default());
        let app = Live::new(bus.clone());
        let mut feeds = app.subscribe();
        let store = Store::open_in_memory().unwrap();
        let tcs = InstrumentKey::new(Exchange::Nse, "TCS");
        for key in [infy(), tcs.clone()] {
            let played = minutes(day(23), 2);
            let saved = store.upsert_candles(&key, Timeframe::Minute1, &played);
            saved.await.unwrap();
        }
        let (r, oms) = (heard_by(&store, app), oms());
        bus.publish(tick("INFY", dec!(1500)));
        for key in [infy(), infy(), tcs] {
            r.start(&oms, key, None, Speed(1)).await.unwrap();
            sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            ticks(&mut feeds),
            [
                heard("INFY", "100", true),
                // Again: still replayed, so no live price between.
                heard("INFY", "100", true),
                heard("INFY", "1500", false),
                heard("TCS", "100", true),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn its_orders_fill_in_a_book_of_its_own() {
        let (r, oms) = (stored().await, oms());
        oms.submit(&order("INFY", OrderType::Limit), None)
            .await
            .unwrap();
        let today = oms.orders().await.unwrap().rows;
        r.start(&oms, infy(), Some(day(23)), Speed(1))
            .await
            .unwrap();
        r.step().await.unwrap();
        // Flat, and filled at the next price played.
        assert_eq!(oms.orders().await.unwrap().rows, []);
        oms.submit(&order("INFY", OrderType::Market), None)
            .await
            .unwrap();
        let waiting = oms.orders().await.unwrap().rows;
        assert_eq!(waiting[0].order.status, OrderStatus::Open);
        r.step().await.unwrap();
        let rows = oms.orders().await.unwrap().rows;
        assert_eq!((rows.len(), rows[0].broker), (1, REPLAY_ID));
        assert_eq!(rows[0].order.status, OrderStatus::Complete);
        assert_eq!(rows[0].order.average_price, Some(dec!(110)));
        // Only what is played, and never the usual broker.
        let other = oms.submit(&order("TCS", OrderType::Limit), None).await;
        assert!(matches!(other, Err(OmsError::NotReplayed(k)) if k == infy()));
        let theirs = oms.cancel(PAPER_ID, &today[0].order.broker_order_id).await;
        assert!(matches!(theirs, Err(OmsError::NotActive { .. })));

        // Starting again is flat again.
        r.start(&oms, infy(), Some(day(22)), Speed(1))
            .await
            .unwrap();
        assert_eq!(oms.orders().await.unwrap().rows, []);

        r.stop(&oms).unwrap();
        assert_eq!(oms.orders().await.unwrap().rows, today);
        // A replayed price values nothing once it is over.
        let after = oms.submit(&order("INFY", OrderType::Market), None).await;
        assert!(matches!(after, Err(OmsError::Risk(RiskError::NoPrice))));
        assert!(matches!(r.stop(&oms), Err(ReplayError::NotRunning)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replayed_limit_fills_on_the_right_candle() {
        let (r, oms) = (stored().await, oms());
        let day = Some(day(23));
        r.start(&oms, infy(), day, Speed(1)).await.unwrap();
        r.step().await.unwrap();
        let sell = OrderRequest {
            side: Side::Sell,
            price: Some(dec!(122)),
            ..order("INFY", OrderType::Limit)
        };
        oms.submit(&sell, None).await.unwrap();
        // The second candle's high is 114, the third's 124.
        r.step().await.unwrap();
        let rows = oms.orders().await.unwrap().rows;
        assert_eq!(rows[0].order.status, OrderStatus::Open);
        r.step().await.unwrap();
        let rows = oms.orders().await.unwrap().rows;
        assert_eq!(rows[0].order.status, OrderStatus::Complete);
        assert_eq!(rows[0].order.average_price, Some(dec!(122)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_replay_is_a_closed_market() {
        let (r, oms) = (stored().await, oms());
        let day = Some(day(22));
        r.start(&oms, infy(), day, Speed(1)).await.unwrap();
        r.step().await.unwrap();
        let low = OrderRequest {
            product: Product::Cnc,
            price: Some(dec!(50)),
            ..order("INFY", OrderType::Limit)
        };
        oms.submit(&low, None).await.unwrap();
        r.step().await.unwrap();
        assert_eq!(r.status()["state"], "finished");
        let ended = &oms.orders().await.unwrap().rows[0].order;
        assert_eq!(ended.status, OrderStatus::Cancelled);
        assert_eq!(ended.reason.as_deref(), Some("session closed"));
        let late = oms.submit(&low, None).await;
        let Err(OmsError::Broker(BrokerError::MarketClosed(key))) = late else {
            panic!("{late:?}");
        };
        assert_eq!(key, infy());
    }

    #[tokio::test(start_paused = true)]
    async fn a_replayed_day_squares_off_too() {
        let store = Store::open_in_memory().unwrap();
        let whole = minutes(day(23), 375);
        store
            .upsert_candles(&infy(), Timeframe::Minute1, &whole)
            .await
            .unwrap();
        let (r, oms) = (on(&store), oms());
        r.start(&oms, infy(), None, Speed(1)).await.unwrap();
        r.step().await.unwrap();
        let buy = order("INFY", OrderType::Market);
        oms.submit(&buy, None).await.unwrap();
        for _ in 1..375 {
            r.step().await.unwrap();
        }
        assert_eq!(r.status()["state"], "finished");
        let held = oms.positions().await.unwrap().rows;
        assert_eq!(held[0].position.net_quantity, 0);
        let rows = oms.orders().await.unwrap().rows;
        assert_eq!(rows.len(), 2);
        let own = &rows[1].order;
        assert_eq!(own.request.strategy.as_deref(), Some("AUTO_SQUARE_OFF"));
        // 15:15 is the 361st candle: it opens at 3700, then dips to 3699.
        assert_eq!(own.average_price, Some(dec!(3699)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_replay_is_freed() {
        let (r, oms) = (stored().await, oms());
        r.start(&oms, infy(), None, Speed(1)).await.unwrap();
        r.step().await.unwrap();
        let (paper, bus) = {
            let running = r.running();
            let running = running.as_ref().unwrap();
            let bus = Arc::downgrade(&running.run.bus);
            (Arc::downgrade(&running.paper), bus)
        };
        r.stop(&oms).unwrap();
        sleep(Duration::from_millis(1)).await;
        assert!(paper.upgrade().is_none() && bus.upgrade().is_none());
    }

    #[tokio::test]
    async fn only_sessions_with_candles_can_be_played() {
        let (r, oms) = (stored().await, oms());
        assert_eq!(r.sessions(&infy()).await.unwrap(), [day(22), day(23)]);
        for d in [21, 25] {
            let refused = r.start(&oms, infy(), Some(day(d)), Speed(1)).await;
            assert!(matches!(refused, Err(ReplayError::NoCandlesOn(..))), "{d}");
        }
        let tcs = InstrumentKey::new(Exchange::Nse, "TCS");
        let refused = r.start(&oms, tcs, None, Speed(1)).await;
        assert!(matches!(refused, Err(ReplayError::NoCandles(_))));
        assert_eq!(r.status(), json!({ "state": "off" }));
        assert_eq!(oms.broker().id(), PAPER_ID);
    }

    #[test]
    fn requests_parse() {
        let parse = |v| serde_json::from_value::<Action>(v);
        let start = json!({"action": "start", "symbol": "INFY", "exchange": "NSE"});
        assert_eq!(
            parse(start).unwrap(),
            Action::Start {
                symbol: "INFY".into(),
                exchange: Exchange::Nse,
                date: None,
                speed: Speed(1),
            }
        );
        assert_eq!(
            parse(json!({"action": "speed", "speed": 20})).unwrap(),
            Action::Speed { speed: Speed(20) }
        );
        assert_eq!(parse(json!({"action": "step"})).unwrap(), Action::Step);
        for bad in [
            json!({"action": "speed", "speed": 2}),
            json!({"action": "rewind"}),
            json!({"action": "start", "symbol": "INFY"}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_carry_a_code() {
        let code = |e| {
            let (status, Json(body)) = refused(&e);
            (status.as_u16(), body["code"].as_str().unwrap().to_owned())
        };
        assert_eq!(code(ReplayError::NotRunning), (409, "no_replay".into()));
        assert_eq!(
            code(ReplayError::NoCandles(infy())),
            (404, "no_candles".into())
        );
        assert_eq!(
            code(ReplayError::OrderPending),
            (502, "broker_unavailable".into())
        );
    }
}

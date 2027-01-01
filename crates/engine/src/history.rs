//! The history service and `GET /api/v1/history` (docs/SPEC.md, Nuvama data
//! and history store, History).
//!
//! Opening a symbol starts one background job per instrument and timeframe.
//! It first fetches what is newer than the stored history, then fills in
//! backwards to 60 days of 1m or 5 years of daily candles, newest page
//! first, writing each page as it arrives. The endpoint answers from the
//! store once the job's first request is back, so the chart shows today
//! without waiting for the rest.
//!
//! The answer adds what ticks know that history does not yet: the minute
//! being built and today's daily candle (`prism_feed::CandleBuilder`), and
//! builds N-minute candles from the 1m ones.
//!
//! Paging, pacing and back-off after a 429 are here, once, for whichever
//! broker is the data source.

use crate::replay::Shown;
use crate::{Shared, authorized, error, unauthorized};
use axum::Json;
use axum::extract::{Query, State, rejection::QueryRejection};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use chrono::{DateTime, Days, Duration, Months, NaiveDate, NaiveTime, Utc};
use prism_broker::{BrokerError, CandlePage, HistorySource};
use prism_core::{Candle, Exchange, InstrumentKey, Tick, Timeframe, ist, ist_date};
use prism_feed::{
    CandleBuilder, DayTicks, MarketHours, Subscriber, aggregate, day_stamp, to_minute, whole_day,
};
use prism_store::{CandleStore, Coverage, StoreError, StoreResult};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration as Wait;
use tokio::sync::watch;
use tokio::time::Instant;

const MINUTE_DAYS: u64 = 60;
const DAILY_YEARS: u32 = 5;
/// Between requests: 8 a second, as OpenAlgo paces them under Nuvama's
/// published 10 a second.
const PACE: Wait = Wait::from_millis(125);
/// After a 429, doubling each time.
const FIRST_BACKOFF: Wait = Wait::from_secs(1);
const RATE_LIMIT_TRIES: u32 = 5;
/// More pages than any fill needs: a guard against paging forever.
const MAX_PAGES: usize = 200;
/// How long an answer waits for the first page before it is sent from the
/// store alone.
const FIRST_PAGE_WAIT: Wait = Wait::from_secs(5);
/// How long after the close the last bars are taken to be final.
const SETTLE: Duration = Duration::minutes(5);

pub const UNAVAILABLE: &str = "History unavailable, showing stored data";

#[derive(Debug, thiserror::Error)]
enum FillError {
    #[error("{0}")]
    Broker(#[from] BrokerError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("the broker returned no candles")]
    NoData,
    #[error("{0} candles in the broker's answer could not be read")]
    Unreadable(usize),
}

type Key = (InstrumentKey, Timeframe);

/// How far a job has come.
#[derive(Debug, Clone, Copy, Default)]
struct Progress {
    /// Whether the first request worked; `None` until it is back. A later
    /// failure turns it to `false`.
    first: Option<bool>,
    done: bool,
}

/// What is known of one instrument and timeframe since the engine started.
#[derive(Clone, Default)]
struct Known {
    job: Option<watch::Receiver<Progress>>,
    /// When the newest candles were last fetched.
    checked: Option<DateTime<Utc>>,
    /// Daily candles only: when the stored candle of the current day was
    /// read from history. See [`Inner::daily`].
    today_read: Option<DateTime<Utc>>,
    /// The broker has nothing older than what is covered.
    exhausted: bool,
}

/// What to say about the stored candles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    /// The broker could not be read: stored candles only.
    pub unavailable: bool,
    /// Older candles, or a slow first page, are still arriving.
    pub filling: bool,
}

#[derive(Clone)]
pub struct History {
    inner: Arc<Inner>,
}

/// What ticks have built.
struct Live {
    /// Hears each finished minute once.
    app: crate::live::Live,
    builder: CandleBuilder,
    /// Finished minutes not in the store yet.
    unsaved: VecDeque<(InstrumentKey, Candle)>,
    /// The last write failed.
    failing: bool,
}

impl Live {
    fn new(hours: Arc<MarketHours>, app: crate::live::Live) -> Self {
        Self {
            app,
            builder: CandleBuilder::new(hours),
            unsaved: VecDeque::new(),
            failing: false,
        }
    }

    /// Whether the tick finished a minute.
    fn push(&mut self, tick: &Tick, now: DateTime<Utc>) -> bool {
        let Some(candle) = self.builder.push(tick, now) else {
            return false;
        };
        self.app.candle(&tick.instrument, &candle);
        self.unsaved.push_back((tick.instrument.clone(), candle));
        true
    }

    /// Whether there is anything to store.
    fn take_finished(&mut self, now: DateTime<Utc>) -> bool {
        for (key, candle) in self.builder.take_finished(now) {
            self.app.candle(&key, &candle);
            self.unsaved.push_back((key, candle));
        }
        !self.unsaved.is_empty()
    }

    /// The minutes the store may not have: finished ones, and the one being
    /// built.
    fn minutes(&self, key: &InstrumentKey) -> Vec<Candle> {
        let unsaved = self.unsaved.iter().filter(|(k, _)| k == key);
        unsaved
            .map(|(_, c)| c.clone())
            .chain(self.builder.current(key))
            .collect()
    }
}

/// Adds `live` minutes that start in `[from, to)` to the stored ones, which
/// win.
fn add_live(
    minutes: &mut Vec<Candle>,
    live: &[Candle],
    (from, to): (DateTime<Utc>, DateTime<Utc>),
) {
    for c in live.iter().filter(|c| from <= c.time && c.time < to) {
        if let Err(at) = minutes.binary_search_by_key(&c.time, |m| m.time) {
            minutes.insert(at, c.clone());
        }
    }
}

struct Inner {
    source: Arc<dyn HistorySource>,
    store: Arc<dyn CandleStore>,
    hours: Arc<MarketHours>,
    live: Mutex<Live>,
    known: Mutex<HashMap<Key, Known>>,
    /// Written while today's daily candle is stored and its
    /// [`Known::today_read`] set, so a reader gets both from one fetch.
    daily: tokio::sync::RwLock<()>,
    /// When the next request may go out, over every job.
    next_slot: Mutex<Option<Instant>>,
    pace: Wait,
    backoff: Wait,
}

impl History {
    pub fn new(
        source: Arc<dyn HistorySource>,
        store: Arc<dyn CandleStore>,
        hours: Arc<MarketHours>,
        app: crate::live::Live,
    ) -> Self {
        Self::paced(source, store, hours, app, PACE, FIRST_BACKOFF)
    }

    fn paced(
        source: Arc<dyn HistorySource>,
        store: Arc<dyn CandleStore>,
        hours: Arc<MarketHours>,
        app: crate::live::Live,
        pace: Wait,
        backoff: Wait,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                source,
                store,
                live: Mutex::new(Live::new(hours.clone(), app)),
                hours,
                known: Mutex::default(),
                daily: tokio::sync::RwLock::default(),
                next_slot: Mutex::default(),
                pace,
                backoff,
            }),
        }
    }

    /// Waits until a request to Nuvama may go out. First prices take turns
    /// with history: Nuvama's limit is for both.
    pub async fn wait_for_slot(&self) {
        self.inner.wait_for_slot().await;
    }

    /// Brings the stored candles up to date, and waits for the newest page
    /// only. A second open joins the job already running.
    pub async fn open(&self, key: &InstrumentKey, tf: Timeframe, now: DateTime<Utc>) -> Opened {
        let mut job = self.job(key, tf, now);
        let first = tokio::time::timeout(
            FIRST_PAGE_WAIT,
            job.wait_for(|p| p.first.is_some() || p.done),
        )
        .await;
        match first {
            Ok(Ok(p)) => Opened {
                unavailable: p.first != Some(true),
                filling: !p.done,
            },
            // The job ended without a word: it panicked.
            Ok(Err(_)) => Opened {
                unavailable: true,
                filling: false,
            },
            Err(_) => Opened {
                unavailable: false,
                filling: true,
            },
        }
    }

    /// The running job for `key`, or a new one.
    fn job(
        &self,
        key: &InstrumentKey,
        tf: Timeframe,
        now: DateTime<Utc>,
    ) -> watch::Receiver<Progress> {
        let id = (key.clone(), tf);
        let mut known = self.inner.known();
        let entry = known.entry(id.clone()).or_default();
        if let Some(job) = &entry.job {
            // An error here means the job is gone.
            if !job.borrow().done && job.has_changed().is_ok() {
                return job.clone();
            }
        }
        let (tx, rx) = watch::channel(Progress::default());
        entry.job = Some(rx.clone());
        drop(known);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let result = inner.fill(&id, now, &tx).await;
            if let Err(e) = &result {
                tracing::warn!(instrument = %id.0, timeframe = ?id.1, error = %e, "history fetch stopped");
            }
            tx.send_modify(|p| {
                p.first = Some(result.is_ok());
                p.done = true;
            });
        });
        rx
    }

    /// Builds candles from `ticks` and stores each finished minute. Ends
    /// when the bus is gone.
    pub async fn build(self, mut ticks: Subscriber) {
        let mut every = tokio::time::interval(Wait::from_secs(1));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let save = tokio::select! {
                // Waiting ticks first: the clock must not finish a minute
                // whose ticks are already here.
                biased;
                tick = ticks.recv() => {
                    let Some(tick) = tick else { return };
                    self.inner.live().push(&tick, Utc::now())
                }
                // Also tries again what could not be stored.
                _ = every.tick() => self.inner.live().take_finished(Utc::now()),
            };
            if save {
                self.save_finished().await;
            }
        }
    }

    /// Stores the finished minutes. One leaves [`Live`] only once it is in
    /// the store, so a chart never misses it; one that can't be stored waits
    /// for the next call. Only [`History::build`] calls this.
    async fn save_finished(&self) {
        loop {
            let Some((key, candle)) = self.inner.live().unsaved.front().cloned() else {
                return;
            };
            let saved = self
                .inner
                .store
                .insert_missing_candle(&key, Timeframe::Minute1, &candle)
                .await;
            let mut live = self.inner.live();
            match saved {
                Ok(()) => {
                    live.unsaved.pop_front();
                    live.failing = false;
                }
                Err(e) => {
                    // Once, not every second.
                    if !std::mem::replace(&mut live.failing, true) {
                        tracing::error!(instrument = %key, error = %e, "finished candles can't be stored, trying again");
                    }
                    // Another may still work.
                    live.unsaved.rotate_left(1);
                    return;
                }
            }
        }
    }

    /// The candles of `interval` that start in `[from, to)`, oldest first,
    /// the one still forming included. `from` and `to` are the starts of
    /// days.
    async fn candles(
        &self,
        key: &InstrumentKey,
        interval: Interval,
        (from, to): (DateTime<Utc>, DateTime<Utc>),
        now: DateTime<Utc>,
        unavailable: bool,
    ) -> StoreResult<Vec<Candle>> {
        let hours = &self.inner.hours;
        // Before the store is read: a minute leaves here only once it is
        // stored, so it is in one or the other.
        let (live, forming, ticks) = {
            let l = self.inner.live();
            let forming = l.builder.current(key);
            (l.minutes(key), forming, l.builder.day(key, ist_date(now)))
        };
        let (mut stored, fetched) = {
            let _daily = self.inner.daily.read().await;
            let stored = self.stored(key, interval.source(), from, to).await?;
            let fetched = match interval {
                Interval::Minutes(_) => None,
                Interval::Day => self.today_read(key).await?,
            };
            (stored, fetched)
        };
        match interval {
            Interval::Minutes(n) => {
                add_live(&mut stored, &live, (from, to));
                Ok(aggregate(&stored, n, |date| {
                    hours.session_on(key, date).map(|(open, _)| open)
                }))
            }
            Interval::Day => {
                let date = ist_date(now);
                let today = day_stamp(date);
                let Some((open, close)) = hours.session_on(key, date) else {
                    return Ok(stored);
                };
                if !(from <= today && today < to) || now < open {
                    return Ok(stored);
                }
                let has_today = stored.last().is_some_and(|c| c.time == today);
                // After the close history has the official close, which is
                // not the last trade.
                if has_today && now >= close && !unavailable {
                    return Ok(stored);
                }
                // Whose close is the latest: history's, the minutes' or the
                // ticks'?
                let mut newest = None;
                if !has_today || unavailable {
                    let day = (day_start(Timeframe::Minute1, date), close);
                    let mut minutes = self.stored(key, Timeframe::Minute1, day.0, day.1).await?;
                    add_live(&mut minutes, &live, day);
                    newest = minutes.last().map(|m| m.time);
                    let built = whole_day(date, &minutes);
                    match (stored.last_mut().filter(|_| has_today), built) {
                        // The stored day may be older than the minutes.
                        (Some(c), Some(built)) => {
                            c.high = c.high.max(built.high);
                            c.low = c.low.min(built.low);
                            // Ticks know the day's whole volume. Without it,
                            // add what traded after the read.
                            let known = ticks.as_ref().is_some_and(|t| t.candle.volume > 0);
                            if let (Some(f), false) = (fetched, known) {
                                let since = minutes.iter().filter(|m| m.time >= f);
                                c.volume += since.map(|m| m.volume).sum::<u64>();
                            }
                            c.volume = c.volume.max(built.volume);
                            // The minute being built is as new as its last
                            // tick, a finished one as its end.
                            let as_of = match &ticks {
                                Some(t) if minutes.last() == forming.as_ref() => Some(t.at),
                                _ => newest.map(|m| m + Duration::minutes(1)),
                            };
                            if fetched.is_none() || as_of > fetched {
                                c.close = built.close;
                            }
                        }
                        (None, built) => stored.extend(built),
                        (Some(_), None) => {}
                    }
                }
                let candle = stored.last_mut().filter(|c| c.time == today);
                if let (Some(c), Some(DayTicks { candle: day, at })) = (candle, ticks) {
                    c.high = c.high.max(day.high);
                    c.low = c.low.min(day.low);
                    c.volume = c.volume.max(day.volume);
                    // The last tick may be from before the fetch, or its
                    // minute finished while the store was read.
                    if fetched.is_none_or(|f| at >= f) && newest.is_none_or(|m| m < to_minute(at)) {
                        c.close = day.close;
                    }
                }
                Ok(stored)
            }
        }
    }

    /// The candles of a chart whose instrument is being replayed: stored
    /// ones up to the day played, then what has been played of it.
    async fn replayed(
        &self,
        key: &InstrumentKey,
        interval: Interval,
        (from, to): (DateTime<Utc>, DateTime<Utc>),
        shown: Shown,
    ) -> StoreResult<Vec<Candle>> {
        let day = day_start(interval.source(), shown.date);
        let mut stored = self
            .stored(key, interval.source(), from, to.min(day))
            .await?;
        let in_range = from <= day && day < to;
        match interval {
            Interval::Minutes(n) => {
                stored.extend(shown.minutes.into_iter().filter(|_| in_range));
                let hours = &self.inner.hours;
                Ok(aggregate(&stored, n, |date| {
                    hours.session_on(key, date).map(|(open, _)| open)
                }))
            }
            Interval::Day => {
                stored.extend(whole_day(shown.date, &shown.minutes).filter(|_| in_range));
                Ok(stored)
            }
        }
    }

    /// Stored candles with bar starts in `[from, to)`, oldest first.
    async fn stored(
        &self,
        key: &InstrumentKey,
        tf: Timeframe,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StoreResult<Vec<Candle>> {
        self.inner.store.candles(key, tf, from, to).await
    }

    /// When history read today's stored daily candle, if it did. From
    /// before a restart, only the coverage knows.
    async fn today_read(&self, key: &InstrumentKey) -> StoreResult<Option<DateTime<Utc>>> {
        let id = (key.clone(), Timeframe::Day1);
        let read = self.inner.known().get(&id).and_then(|k| k.today_read);
        let covered = self.inner.store.coverage(key, Timeframe::Day1).await?;
        Ok(read.max(covered.and_then(|c| c.checked)))
    }

    async fn is_stored(&self, key: &InstrumentKey, tf: Timeframe) -> StoreResult<bool> {
        Ok(self.inner.store.last_candle_time(key, tf).await?.is_some())
    }
}

impl Inner {
    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, id: &Key, change: impl FnOnce(&mut Known)) {
        change(self.known().entry(id.clone()).or_default());
    }

    async fn fill(
        &self,
        id: &Key,
        now: DateTime<Utc>,
        progress: &watch::Sender<Progress>,
    ) -> Result<(), FillError> {
        let (key, tf) = id;
        let start = window_start(*tf, ist_date(now));
        let end = fetch_end(*tf, now);
        let Known {
            checked, exhausted, ..
        } = self.known().get(id).cloned().unwrap_or_default();
        let first_back = || {
            progress.send_modify(|p| {
                p.first.get_or_insert(true);
            })
        };

        // Coverage that ended before the window is of no use: start again.
        let covered = self.store.coverage(key, *tf).await?;
        let mut covered = match covered.filter(|c| c.last >= start) {
            Some(c) if self.is_current(id, now, c.last, checked) => c,
            Some(c) => {
                // The gap, newest page first. It counts as covered only once
                // it joins what is stored: a fetch cut short would otherwise
                // leave a hole no later open would see.
                let mut newest = None;
                let mut to = end;
                for _ in 0..MAX_PAGES {
                    let page = self.page(id, now, c.last, to).await?;
                    newest = newest.or(page.candles.last().map(|k| k.time));
                    match page.older {
                        Some(older) if older > c.last => to = older,
                        // The bar at `c.last` exists, so an empty answer is
                        // a failure, not the end.
                        None if page.candles.is_empty() => return Err(FillError::NoData),
                        _ => break,
                    }
                    if newest.is_some() {
                        first_back();
                    }
                }
                let joined = Coverage {
                    from: c.from,
                    last: newest.ok_or(FillError::NoData)?,
                    checked: Some(now),
                };
                self.store.save_coverage(key, *tf, joined).await?;
                self.remember(id, |k| k.checked = Some(now));
                first_back();
                joined
            }
            None => {
                let page = self.page(id, now, start, end).await?;
                let Some(newest) = page.candles.last() else {
                    // Older pages only means it has not traded since `start`.
                    return page.older.map(|_| ()).ok_or(FillError::NoData);
                };
                let c = Coverage {
                    from: page.older.unwrap_or(page.candles[0].time),
                    last: newest.time,
                    checked: Some(now),
                };
                self.store.save_coverage(key, *tf, c).await?;
                self.remember(id, |k| {
                    k.checked = Some(now);
                    k.exhausted = page.older.is_none();
                });
                first_back();
                if page.older.is_none() {
                    return Ok(());
                }
                c
            }
        };

        if exhausted {
            return Ok(());
        }
        for _ in 0..MAX_PAGES {
            if covered.from <= start {
                break;
            }
            let page = self.page(id, now, start, covered.from).await?;
            first_back();
            let Some(older) = page.older else {
                // Also how the real 1m depth is measured.
                tracing::info!(
                    instrument = %key,
                    timeframe = ?tf,
                    oldest = %covered.from.with_timezone(&ist()),
                    "the broker has no older candles"
                );
                self.remember(id, |k| k.exhausted = true);
                break;
            };
            covered.from = older;
            self.store.save_coverage(key, *tf, covered).await?;
        }
        Ok(())
    }

    /// Whether nothing new can have finished since `last`, the newest bar
    /// covered, or since the last fetch.
    fn is_current(
        &self,
        (key, tf): &Key,
        now: DateTime<Utc>,
        last: DateTime<Utc>,
        checked: Option<DateTime<Utc>>,
    ) -> bool {
        let minute = to_minute(now);
        if checked.is_some_and(|c| to_minute(c) == minute) {
            return true;
        }
        let today = ist_date(now);
        // No market break is close to two weeks long.
        let session = (0..15)
            .filter_map(|back| self.hours.session_on(key, today - Days::new(back)))
            .find(|(open, _)| *open < minute);
        let Some((_, close)) = session else {
            return false;
        };
        checked.is_some_and(|c| c >= close + SETTLE)
            // Until then the last bars can still change, and today's daily
            // candle does all day.
            || (*tf == Timeframe::Minute1
                && minute < close
                && last + Duration::minutes(1) >= minute)
    }

    /// One request, paced, tried again after a 429, and written to the
    /// store. A page with unreadable candles is an error once the others are
    /// written, so nothing counts it as covered.
    async fn page(
        &self,
        id: &Key,
        now: DateTime<Utc>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<CandlePage, FillError> {
        let (key, tf) = id;
        let mut backoff = self.backoff;
        let mut tries = 1;
        let mut page = loop {
            self.wait_for_slot().await;
            match self.source.fetch_candles(key, *tf, from, to).await {
                Err(BrokerError::RateLimited) if tries < RATE_LIMIT_TRIES => {
                    tracing::warn!(instrument = %key, retry_in = ?backoff, "history is rate limited");
                    tokio::time::sleep(backoff).await;
                    backoff *= 2;
                    tries += 1;
                }
                other => break other?,
            }
        };
        if *tf == Timeframe::Minute1 {
            self.drop_pre_open(key, &mut page.candles);
        }
        let today = day_stamp(ist_date(now));
        if *tf == Timeframe::Day1 && page.candles.iter().any(|c| c.time == today) {
            let _daily = self.daily.write().await;
            self.store.upsert_candles(key, *tf, &page.candles).await?;
            self.remember(id, |k| k.today_read = Some(now));
        } else {
            self.store.upsert_candles(key, *tf, &page.candles).await?;
        }
        if page.unreadable > 0 {
            return Err(FillError::Unreadable(page.unreadable));
        }
        Ok(page)
    }

    async fn wait_for_slot(&self) {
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

    /// Drops bars before the session open. Nuvama reports the pre-open
    /// match on special sessions; its prices fall outside the daily
    /// candle's range, so folding them into the first bar (as OpenAlgo
    /// does) would give the day a false open, high and low.
    fn drop_pre_open(&self, key: &InstrumentKey, candles: &mut Vec<Candle>) {
        let mut session: Option<(NaiveDate, Option<DateTime<Utc>>)> = None;
        candles.retain(|c| {
            let date = ist_date(c.time);
            let open = match session {
                Some((d, open)) if d == date => open,
                _ => self.hours.session_on(key, date).map(|(open, _)| open),
            };
            session = Some((date, open));
            open.is_none_or(|open| c.time >= open)
        });
    }
}

/// Where a bar of `tf` on `date` can first start: IST midnight, or for a
/// daily bar its stamp, 00:00 UTC of the date.
fn day_start(tf: Timeframe, date: NaiveDate) -> DateTime<Utc> {
    let midnight = date.and_time(NaiveTime::MIN);
    match tf {
        Timeframe::Minute1 | Timeframe::Minute5 | Timeframe::Minute15 => midnight
            .and_local_timezone(ist())
            .single()
            .expect("IST has no gaps")
            .to_utc(),
        Timeframe::Day1 => midnight.and_utc(),
    }
}

/// How far back an open fills in.
/// Where a chart ending on `last` starts if no start is asked for.
fn window_start(tf: Timeframe, last: NaiveDate) -> DateTime<Utc> {
    let date = match tf {
        Timeframe::Minute1 | Timeframe::Minute5 | Timeframe::Minute15 => {
            last - Days::new(MINUTE_DAYS)
        }
        Timeframe::Day1 => last - Months::new(12 * DAILY_YEARS),
    };
    day_start(tf, date)
}

/// Finished minutes only (the candle builder makes the current one), and
/// today's daily candle as it stands.
fn fetch_end(tf: Timeframe, now: DateTime<Utc>) -> DateTime<Utc> {
    match tf {
        Timeframe::Minute1 | Timeframe::Minute5 | Timeframe::Minute15 => to_minute(now),
        Timeframe::Day1 => day_start(tf, ist_date(now) + Days::new(1)),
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
/// in OpenAlgo's names. The dates are IST and both included; without them
/// the answer holds everything an open fills in.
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
    /// What it is built from.
    fn source(self) -> Timeframe {
        match self {
            Self::Minutes(_) => Timeframe::Minute1,
            Self::Day => Timeframe::Day1,
        }
    }
}

/// One candle, in OpenAlgo's field names; `timestamp` is the bar's start in
/// Unix seconds, prices are text like everywhere in this API.
pub(crate) fn row(c: &Candle) -> serde_json::Value {
    json!({
        "timestamp": c.time.timestamp(),
        "open": c.open,
        "high": c.high,
        "low": c.low,
        "close": c.close,
        "volume": c.volume,
    })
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
    let tf = q.interval.source();
    let key = InstrumentKey::new(q.exchange, q.symbol.trim().to_uppercase());
    let now = Utc::now();
    let full = st.history.inner.hours.full_session(&key, ist_date(now));
    if let (Interval::Minutes(n), Some(full)) = (q.interval, full)
        && i64::from(n) > full
    {
        return invalid(format!("an interval is at most one session, {full}m"));
    }
    let shown = st.replay.shown(&key);
    // A replayed chart's last day is the one played, however long ago.
    let last = shown.as_ref().map_or(ist_date(now), |s| s.date);
    let from = q
        .start_date
        .map_or_else(|| window_start(tf, last), |d| day_start(tf, d));
    let Some(after) = q.end_date.unwrap_or(ist_date(now)).succ_opt() else {
        return invalid("end_date is out of range".into());
    };
    let to = day_start(tf, after);
    if from >= to {
        return invalid("start_date is after end_date".into());
    }

    let failed = |e: StoreError| {
        tracing::error!(error = %e, "stored candles could not be read");
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "stored candles could not be read",
        )
    };
    let answer = |candles: &[Candle], opened: Opened| {
        (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "data": candles.iter().map(row).collect::<Vec<_>>(),
                "filling": opened.filling,
                "warning": opened.unavailable.then_some(UNAVAILABLE),
            })),
        )
    };
    // A replayed chart must not show what is still to come.
    if let Some(shown) = shown {
        let candles = st.history.replayed(&key, q.interval, (from, to), shown);
        let opened = Opened {
            unavailable: false,
            filling: false,
        };
        return match candles.await {
            Ok(candles) => answer(&candles, opened),
            Err(e) => failed(e),
        };
    }
    // A contract that has expired is no longer listed, but its stored
    // candles can still be read.
    let listed = st.symbols.current().get(&key).is_some();
    if !listed {
        match st.history.is_stored(&key, tf).await {
            Ok(true) => {}
            Ok(false) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "unknown_symbol",
                    format!("{key} is not in the symbol master"),
                );
            }
            Err(e) => return failed(e),
        }
    }
    let opened = if listed {
        st.history.open(&key, tf, now).await
    } else {
        Opened {
            unavailable: true,
            filling: false,
        }
    };
    let candles = st
        .history
        .candles(&key, q.interval, (from, to), now, opened.unavailable);
    match candles.await {
        Ok(candles) => answer(&candles, opened),
        Err(e) => failed(e),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use prism_broker::BrokerResult;
    use prism_calendar::Calendar;
    use prism_store::Store;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn utc(s: &str) -> DateTime<Utc> {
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

    type Range = (DateTime<Utc>, DateTime<Utc>);

    /// A broker holding `bars`, giving `per_page` a request.
    #[derive(Default)]
    struct Fake {
        bars: Mutex<Vec<Candle>>,
        per_page: usize,
        asked: Mutex<Vec<Range>>,
        /// Errors for the next requests; `None` lets one through.
        errors: Mutex<Vec<Option<BrokerError>>>,
        /// Sent, but not readable.
        unreadable: Mutex<Vec<DateTime<Utc>>>,
    }

    impl Fake {
        fn new(bars: Vec<Candle>, per_page: usize) -> Arc<Self> {
            Arc::new(Self {
                bars: Mutex::new(bars),
                per_page,
                ..Self::default()
            })
        }

        fn asked(&self) -> Vec<Range> {
            std::mem::take(&mut self.asked.lock().unwrap())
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

        async fn fetch_candles(
            &self,
            _: &InstrumentKey,
            _: Timeframe,
            from: DateTime<Utc>,
            to: DateTime<Utc>,
        ) -> BrokerResult<CandlePage> {
            self.asked.lock().unwrap().push((from, to));
            let mut errors = self.errors.lock().unwrap();
            if !errors.is_empty()
                && let Some(e) = errors.remove(0)
            {
                return Err(e);
            }
            let mut page = self.bars.lock().unwrap().clone();
            page.retain(|c| c.time < to);
            let page = page.split_off(page.len().saturating_sub(self.per_page));
            let older = page.first().map(|c| c.time);
            let bad = self.unreadable.lock().unwrap().clone();
            let (unreadable, candles): (Vec<_>, _) = page
                .into_iter()
                .filter(|c| c.time >= from)
                .partition(|c| bad.contains(&c.time));
            Ok(CandlePage {
                candles,
                older,
                unreadable: unreadable.len(),
            })
        }
    }

    fn service(source: Arc<Fake>, store: &Store) -> History {
        heard_by(source, store, crate::live::Live::new(Arc::default()))
    }

    fn heard_by(source: Arc<Fake>, store: &Store, app: crate::live::Live) -> History {
        History::paced(
            source,
            Arc::new(store.clone()),
            Arc::new(MarketHours::new(Calendar::nse())),
            app,
            Wait::ZERO,
            Wait::from_millis(1),
        )
    }

    /// For tests that need no history.
    pub(crate) fn nothing() -> History {
        service(Fake::new(vec![], 1), &Store::open_in_memory().unwrap())
    }

    /// Opens and waits for the whole job.
    async fn open_fully(h: &History, tf: Timeframe, now: DateTime<Utc>) -> Opened {
        let opened = h.open(&infy(), tf, now).await;
        let job = h.inner.known()[&(infy(), tf)].job.clone();
        job.unwrap().wait_for(|p| p.done).await.unwrap();
        opened
    }

    async fn closes(h: &History, tf: Timeframe) -> Vec<Decimal> {
        let (from, to) = (utc("2000-01-01T00:00:00Z"), utc("2100-01-01T00:00:00Z"));
        let all = h.stored(&infy(), tf, from, to).await.unwrap();
        all.into_iter().map(|c| c.close).collect()
    }

    const M1: Timeframe = Timeframe::Minute1;

    /// `n` one-minute bars from 09:15 IST on a December 2026 day.
    fn minutes(day: u32, n: i64) -> Vec<Candle> {
        let open = utc(&format!("2026-12-{day}T03:45:00Z"));
        (0..n)
            .map(|i| bar(open + Duration::minutes(i), Decimal::from(day)))
            .collect()
    }

    #[tokio::test]
    async fn a_replayed_chart_ends_at_the_minute_played() {
        let store = Store::open_in_memory().unwrap();
        let h = service(Fake::new(vec![], 1), &store);
        for (day, n) in [(21, 2), (22, 5), (23, 5)] {
            store
                .upsert_candles(&infy(), M1, &minutes(day, n))
                .await
                .unwrap();
        }
        let daily = |d: &str| bar(utc(d), dec!(99));
        let days = [daily("2026-12-21T00:00:00Z"), daily("2026-12-22T00:00:00Z")];
        store
            .upsert_candles(&infy(), Timeframe::Day1, &days)
            .await
            .unwrap();
        let shown = || Shown {
            date: "2026-12-22".parse().unwrap(),
            minutes: minutes(22, 3),
        };
        let all = (utc("2026-12-01T00:00:00Z"), utc("2026-12-31T00:00:00Z"));
        let get =
            async |interval, range| h.replayed(&infy(), interval, range, shown()).await.unwrap();
        let mut want = minutes(21, 2);
        want.extend(minutes(22, 3));
        assert_eq!(get(Interval::Minutes(1), all).await, want);
        assert_eq!(get(Interval::Minutes(2), all).await.len(), 3);
        // The day played is made of what was played, not the stored one.
        let day = get(Interval::Day, all).await;
        assert_eq!(day.len(), 2);
        assert_eq!((day[1].close, day[1].volume), (dec!(22), 30));
        // Asked for days before it, it is not there.
        let before = (all.0, day_start(M1, "2026-12-22".parse().unwrap()));
        assert_eq!(get(Interval::Minutes(1), before).await, minutes(21, 2));
    }

    #[tokio::test]
    async fn the_first_open_fills_backwards_and_the_second_fetches_only_the_gap() {
        let store = Store::open_in_memory().unwrap();
        let mut bars = minutes(17, 3);
        bars.extend(minutes(18, 5));
        let source = Fake::new(bars, 3);
        let h = service(source.clone(), &store);

        // 09:20:30 IST on Friday the 18th.
        let opened = open_fully(&h, M1, utc("2026-12-18T03:50:30Z")).await;
        assert!(!opened.unavailable);
        assert_eq!(closes(&h, M1).await.len(), 8);
        let asked = source.asked();
        // Newest first, finished minutes only, then backwards.
        assert_eq!(asked[0].1, utc("2026-12-18T03:50:00Z"));
        assert!(asked.windows(2).all(|w| w[1].1 < w[0].1), "{asked:?}");

        // The same minute asks nothing.
        open_fully(&h, M1, utc("2026-12-18T03:50:50Z")).await;
        assert_eq!(source.asked(), []);

        // Two minutes on, one request from the last stored bar.
        *source.bars.lock().unwrap() = {
            let mut b = minutes(17, 3);
            b.extend(minutes(18, 7));
            b
        };
        open_fully(&h, M1, utc("2026-12-18T03:52:10Z")).await;
        assert_eq!(
            source.asked(),
            [(utc("2026-12-18T03:49:00Z"), utc("2026-12-18T03:52:00Z"))]
        );
        assert_eq!(closes(&h, M1).await.len(), 10);

        // The gap survives a restart, and what is covered is not refetched.
        let h = service(source.clone(), &store);
        open_fully(&h, M1, utc("2026-12-18T03:52:40Z")).await;
        // Only the look for anything older, once per run.
        assert!(
            source
                .asked()
                .iter()
                .all(|(_, to)| *to <= utc("2026-12-17T03:45:00Z"))
        );
    }

    #[tokio::test]
    async fn after_the_close_nothing_is_fetched_twice() {
        let store = Store::open_in_memory().unwrap();
        // An illiquid symbol: its last trade was long before the close.
        let source = Fake::new(minutes(18, 5), 100);
        let h = service(source.clone(), &store);
        open_fully(&h, M1, utc("2026-12-18T11:00:00Z")).await;
        source.asked();
        // Later that evening, and on Sunday.
        for now in ["2026-12-18T15:00:00Z", "2026-12-20T06:00:00Z"] {
            open_fully(&h, M1, utc(now)).await;
        }
        assert_eq!(source.asked(), []);
        // Monday, once a minute has finished.
        open_fully(&h, M1, utc("2026-12-21T03:46:30Z")).await;
        assert_eq!(source.asked().len(), 1);
    }

    #[tokio::test]
    async fn the_last_bar_is_read_again_once_it_has_settled() {
        let store = Store::open_in_memory().unwrap();
        let source = Fake::new(minutes(18, 375), 1000);
        // Half of the closing minute, seconds after the close.
        source.bars.lock().unwrap()[374].close = dec!(1);
        let h = service(source.clone(), &store);
        open_fully(&h, M1, utc("2026-12-18T10:00:05Z")).await;
        assert_eq!(closes(&h, M1).await.last(), Some(&dec!(1)));

        source.bars.lock().unwrap()[374].close = dec!(2);
        open_fully(&h, M1, utc("2026-12-18T12:00:00Z")).await;
        assert_eq!(closes(&h, M1).await.last(), Some(&dec!(2)));
        source.asked();
        open_fully(&h, M1, utc("2026-12-18T13:00:00Z")).await;
        assert_eq!(source.asked(), []);
    }

    #[tokio::test]
    async fn a_refused_older_page_is_asked_for_again() {
        let store = Store::open_in_memory().unwrap();
        let mut bars = minutes(17, 4);
        bars.extend(minutes(18, 4));
        let source = Fake::new(bars, 4);
        let h = service(source.clone(), &store);
        source.fail(vec![None, Some(BrokerError::Rejected("busy".into()))]);
        open_fully(&h, M1, utc("2026-12-18T03:49:30Z")).await;
        assert_eq!(closes(&h, M1).await.len(), 4);
        open_fully(&h, M1, utc("2026-12-18T03:49:50Z")).await;
        assert_eq!(closes(&h, M1).await.len(), 8);
    }

    #[tokio::test]
    async fn a_gap_cut_short_is_fetched_whole_the_next_time() {
        let store = Store::open_in_memory().unwrap();
        let source = Fake::new(minutes(17, 4), 4);
        let h = service(source.clone(), &store);
        open_fully(&h, M1, utc("2026-12-17T03:49:30Z")).await;
        source.asked();

        source.bars.lock().unwrap().extend(minutes(18, 8));
        source.fail(vec![None, Some(BrokerError::Network("down".into()))]);
        let now = utc("2026-12-18T03:53:30Z");
        open_fully(&h, M1, now).await;
        // The newest page is in, with a hole below it.
        assert_eq!(closes(&h, M1).await.len(), 8);
        let c = store.coverage(&infy(), M1).await.unwrap().unwrap();
        assert_eq!(c.last, utc("2026-12-17T03:48:00Z"));

        let opened = open_fully(&h, M1, now).await;
        assert!(!opened.unavailable);
        assert_eq!(closes(&h, M1).await.len(), 12);
    }

    #[tokio::test]
    async fn an_unreadable_candle_is_asked_for_again() {
        let store = Store::open_in_memory().unwrap();
        let source = Fake::new(minutes(18, 3), 10);
        let h = service(source.clone(), &store);
        *source.unreadable.lock().unwrap() = vec![utc("2026-12-18T03:46:00Z")];
        let now = utc("2026-12-18T03:48:30Z");
        // The others are shown, but the page does not count as covered.
        assert!(open_fully(&h, M1, now).await.unavailable);
        assert_eq!(closes(&h, M1).await.len(), 2);
        assert_eq!(store.coverage(&infy(), M1).await.unwrap(), None);

        source.unreadable.lock().unwrap().clear();
        assert!(!open_fully(&h, M1, now).await.unavailable);
        assert_eq!(closes(&h, M1).await.len(), 3);
    }

    #[tokio::test]
    async fn a_failure_after_the_first_page_is_reported_once_the_job_is_done() {
        let store = Store::open_in_memory().unwrap();
        let mut bars = minutes(17, 4);
        bars.extend(minutes(18, 4));
        let source = Fake::new(bars, 4);
        let h = service(source.clone(), &store);
        source.fail(vec![None, Some(BrokerError::Network("down".into()))]);
        let mut job = h.job(&infy(), M1, utc("2026-12-18T03:49:30Z"));
        let p = *job.wait_for(|p| p.done).await.unwrap();
        assert_eq!(p.first, Some(false));
    }

    #[tokio::test]
    async fn a_history_candle_replaces_one_built_from_ticks() {
        let store = Store::open_in_memory().unwrap();
        let from_ticks = bar(utc("2026-12-18T03:46:00Z"), dec!(999));
        store
            .upsert_candles(&infy(), M1, &[from_ticks])
            .await
            .unwrap();
        let h = service(Fake::new(minutes(18, 3), 10), &store);
        open_fully(&h, M1, utc("2026-12-18T03:50:00Z")).await;
        assert_eq!(closes(&h, M1).await, [dec!(18); 3]);
    }

    #[tokio::test]
    async fn a_failed_fetch_leaves_stored_candles_readable() {
        let store = Store::open_in_memory().unwrap();
        let source = Fake::new(minutes(17, 3), 10);
        let h = service(source.clone(), &store);
        let failed = Opened {
            unavailable: true,
            filling: false,
        };
        open_fully(&h, M1, utc("2026-12-17T03:48:30Z")).await;
        source.fail(vec![Some(BrokerError::Unauthorized)]);
        let now = utc("2026-12-18T03:50:00Z");
        assert_eq!(open_fully(&h, M1, now).await, failed);
        assert_eq!(closes(&h, M1).await.len(), 3);
        // An answer without candles counts as a failure too.
        source.bars.lock().unwrap().clear();
        assert_eq!(open_fully(&h, M1, now).await, failed);
        assert_eq!(closes(&h, M1).await.len(), 3);
    }

    #[tokio::test]
    async fn a_429_is_tried_again_but_not_forever() {
        let store = Store::open_in_memory().unwrap();
        let source = Fake::new(minutes(18, 3), 10);
        let h = service(source.clone(), &store);
        let limited = |n| (0..n).map(|_| Some(BrokerError::RateLimited)).collect();
        let now = utc("2026-12-18T03:50:00Z");
        source.fail(limited(5));
        assert!(open_fully(&h, M1, now).await.unavailable);
        assert_eq!(source.asked().len(), 5);
        source.fail(limited(4));
        assert!(!open_fully(&h, M1, now).await.unavailable);
        assert_eq!(closes(&h, M1).await.len(), 3);
    }

    #[tokio::test]
    async fn todays_daily_candle_is_fetched_again_until_the_close() {
        let store = Store::open_in_memory().unwrap();
        let d1 = Timeframe::Day1;
        let day = |d: u32, close| bar(utc(&format!("2026-12-{d}T00:00:00Z")), close);
        let source = Fake::new(vec![day(17, dec!(1)), day(18, dec!(2))], 10);
        let h = service(source.clone(), &store);
        open_fully(&h, d1, utc("2026-12-18T05:00:00Z")).await;
        assert_eq!(source.asked()[0].1, utc("2026-12-19T00:00:00Z"));

        source.bars.lock().unwrap()[1].close = dec!(3);
        open_fully(&h, d1, utc("2026-12-18T11:00:00Z")).await;
        assert_eq!(closes(&h, d1).await, [dec!(1), dec!(3)]);
        source.asked();
        open_fully(&h, d1, utc("2026-12-19T11:00:00Z")).await;
        assert_eq!(source.asked(), []);
    }

    #[test]
    fn bars_before_the_open_are_dropped() {
        let h = nothing();
        // Muhurat trading on 8 November 2026 opened at 14:20 IST.
        let open = utc("2026-11-08T08:50:00Z");
        let at = |m| bar(open + Duration::minutes(m), dec!(105));
        let mut bars = vec![at(-15), at(-1), at(0), at(1)];
        h.inner.drop_pre_open(&infy(), &mut bars);
        assert_eq!(bars, [at(0), at(1)]);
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

    fn tick(at: &str, ltp: Decimal, volume: u64) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume: Some(volume),
            time: utc(at),
            previous_close: None,
        }
    }

    fn feed(h: &History, at: &str, ltp: Decimal, volume: u64) {
        let t = tick(at, ltp, volume);
        h.inner.live().push(&t, t.time);
    }

    async fn on_the_18th(h: &History, i: Interval, now: &str, unavailable: bool) -> Vec<Candle> {
        let date = "2026-12-18".parse().unwrap();
        let tf = i.source();
        let range = (day_start(tf, date), day_start(tf, date + Days::new(1)));
        h.candles(&infy(), i, range, utc(now), unavailable)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_minute_being_built_joins_the_stored_ones() {
        let store = Store::open_in_memory().unwrap();
        // 09:15 to 09:19 are stored, 09:20 is under way.
        let h = service(Fake::new(vec![], 1), &store);
        store
            .upsert_candles(&infy(), M1, &minutes(18, 5))
            .await
            .unwrap();
        feed(&h, "2026-12-18T03:50:10Z", dec!(120), 100);
        feed(&h, "2026-12-18T03:50:20Z", dec!(125), 107);
        let now = "2026-12-18T03:50:30Z";
        let ones = on_the_18th(&h, Interval::Minutes(1), now, false).await;
        assert_eq!(ones.len(), 6);
        let threes = on_the_18th(&h, Interval::Minutes(3), now, false).await;
        assert_eq!(threes.len(), 2);
        let last = &threes[1];
        assert_eq!(last.time, utc("2026-12-18T03:48:00Z"));
        assert_eq!((last.close, last.volume), (dec!(125), 27));
    }

    #[tokio::test]
    async fn todays_daily_candle_follows_the_ticks_until_the_close() {
        let store = Store::open_in_memory().unwrap();
        let today = utc("2026-12-18T00:00:00Z");
        let h = service(Fake::new(vec![bar(today, dec!(105))], 10), &store);
        let d = |now, unavailable| on_the_18th(&h, Interval::Day, now, unavailable);
        feed(&h, "2026-12-18T04:59:00Z", dec!(101), 5);
        open_fully(&h, Timeframe::Day1, utc("2026-12-18T05:00:00Z")).await;
        // The tick is older than the fetch, so the fetched close stands.
        assert_eq!(d("2026-12-18T05:00:00Z", false).await[0].close, dec!(105));

        feed(&h, "2026-12-18T05:01:00Z", dec!(130), 900);
        let c = d("2026-12-18T05:01:01Z", false).await.remove(0);
        assert_eq!(
            (c.open, c.high, c.low, c.close, c.volume),
            (dec!(100), dec!(130), dec!(90), dec!(130), 900)
        );
        // After the close, history's is final unless it can't be read.
        let evening = "2026-12-18T11:00:00Z";
        assert_eq!(d(evening, false).await[0].close, dec!(105));
        assert_eq!(d(evening, true).await[0].close, dec!(130));
    }

    #[tokio::test]
    async fn an_old_stored_day_takes_in_the_minutes_since() {
        let store = Store::open_in_memory().unwrap();
        // Today's daily candle from earlier, then a restart without history.
        let mut day = bar(utc("2026-12-18T00:00:00Z"), dec!(105));
        day.volume = 10;
        store
            .upsert_candles(&infy(), Timeframe::Day1, &[day])
            .await
            .unwrap();
        let mut later = bar(utc("2026-12-18T05:30:00Z"), dec!(150));
        later.high = dec!(160);
        later.volume = 500;
        store.upsert_candles(&infy(), M1, &[later]).await.unwrap();
        let h = service(Fake::new(vec![], 1), &store);
        let now = "2026-12-18T06:30:00Z";
        let c = on_the_18th(&h, Interval::Day, now, true).await.remove(0);
        assert_eq!((c.high, c.close, c.volume), (dec!(160), dec!(150), 500));
        // With history, the stored day is up to date.
        let c = on_the_18th(&h, Interval::Day, now, false).await.remove(0);
        assert_eq!((c.close, c.volume), (dec!(105), 10));
    }

    #[tokio::test]
    async fn the_latest_close_of_today_wins_without_history() {
        let store = Store::open_in_memory().unwrap();
        // An index: no volumes. History was read at 10:30:00 IST.
        let zero = |at: &str, close| Candle {
            volume: 0,
            ..bar(utc(at), close)
        };
        let day = zero("2026-12-18T00:00:00Z", dec!(105));
        store
            .upsert_candles(&infy(), Timeframe::Day1, &[day])
            .await
            .unwrap();
        let read = Coverage {
            from: utc("2026-12-18T00:00:00Z"),
            last: utc("2026-12-18T00:00:00Z"),
            checked: Some(utc("2026-12-18T05:00:00Z")),
        };
        store
            .save_coverage(&infy(), Timeframe::Day1, read)
            .await
            .unwrap();
        let h = service(Fake::new(vec![], 1), &store);
        let close = async || {
            let now = "2026-12-18T06:30:00Z";
            on_the_18th(&h, Interval::Day, now, true).await[0].close
        };
        let minute = async |at: &str, price| {
            let c = zero(at, price);
            store.upsert_candles(&infy(), M1, &[c]).await.unwrap();
        };
        // 10:29 ended before the read, 10:30 after it.
        minute("2026-12-18T04:59:00Z", dec!(101)).await;
        assert_eq!(close().await, dec!(105));
        minute("2026-12-18T05:00:00Z", dec!(102)).await;
        assert_eq!(close().await, dec!(102));
        // A tick is newer still, until a later minute is stored.
        feed(&h, "2026-12-18T05:01:10Z", dec!(103), 0);
        assert_eq!(close().await, dec!(103));
        minute("2026-12-18T05:02:00Z", dec!(104)).await;
        assert_eq!(close().await, dec!(104));
    }

    /// Today's daily candle, read from history at 10:30:20 IST: close 105,
    /// volume 1000.
    async fn read_at_10_30_20(store: &Store) {
        let mut day = bar(utc("2026-12-18T00:00:00Z"), dec!(105));
        day.volume = 1000;
        let d1 = Timeframe::Day1;
        store.upsert_candles(&infy(), d1, &[day]).await.unwrap();
        let read = Coverage {
            from: utc("2026-12-18T00:00:00Z"),
            last: utc("2026-12-18T00:00:00Z"),
            checked: Some(utc("2026-12-18T05:00:20Z")),
        };
        store.save_coverage(&infy(), d1, read).await.unwrap();
    }

    #[tokio::test]
    async fn the_minute_being_built_is_as_new_as_its_last_tick() {
        let store = Store::open_in_memory().unwrap();
        read_at_10_30_20(&store).await;
        let h = service(Fake::new(vec![], 1), &store);
        let close = async || {
            let now = "2026-12-18T05:00:40Z";
            on_the_18th(&h, Interval::Day, now, true).await[0].close
        };
        feed(&h, "2026-12-18T05:00:10Z", dec!(100), 990);
        assert_eq!(close().await, dec!(105));
        feed(&h, "2026-12-18T05:00:30Z", dec!(101), 1010);
        assert_eq!(close().await, dec!(101));
    }

    #[tokio::test]
    async fn minutes_since_the_read_add_to_the_days_volume() {
        let store = Store::open_in_memory().unwrap();
        read_at_10_30_20(&store).await;
        let h = service(Fake::new(vec![], 1), &store);
        let volume = async || {
            let now = "2026-12-18T05:03:30Z";
            on_the_18th(&h, Interval::Day, now, true).await[0].volume
        };
        // 10:30 is partly in what was read; 10:31 and 10:32 are not.
        for (at, volume) in [("05:00", 50), ("05:01", 200), ("05:02", 100)] {
            let mut c = bar(utc(&format!("2026-12-18T{at}:00Z")), dec!(106));
            c.volume = volume;
            store.upsert_candles(&infy(), M1, &[c]).await.unwrap();
        }
        assert_eq!(volume().await, 1300);
        // A tick knows the whole day's.
        feed(&h, "2026-12-18T05:03:10Z", dec!(107), 1340);
        assert_eq!(volume().await, 1340);
    }

    #[tokio::test]
    async fn a_stored_daily_candle_comes_with_the_time_it_was_read() {
        let store = Store::open_in_memory().unwrap();
        let day = |d: u32, close| bar(utc(&format!("2026-12-{d}T00:00:00Z")), close);
        let source = Fake::new(vec![day(17, dec!(1)), day(18, dec!(100))], 10);
        let h = service(source.clone(), &store);
        let d1 = Timeframe::Day1;
        open_fully(&h, d1, utc("2026-12-18T05:00:00Z")).await;
        feed(&h, "2026-12-18T05:01:00Z", dec!(102), 5);

        // The next read stores today's candle, but its coverage is not
        // saved: another candle can't be read.
        source.bars.lock().unwrap()[1].close = dec!(105);
        *source.unreadable.lock().unwrap() = vec![utc("2026-12-17T00:00:00Z")];
        let from = utc("2026-12-17T00:00:00Z");
        let covered = Coverage {
            from,
            last: from,
            checked: Some(utc("2026-12-18T05:00:00Z")),
        };
        store.save_coverage(&infy(), d1, covered).await.unwrap();
        let now = "2026-12-18T05:02:00Z";
        assert!(open_fully(&h, d1, utc(now)).await.unavailable);
        assert_eq!(store.coverage(&infy(), d1).await.unwrap(), Some(covered));
        // The tick is older than the candle.
        for unavailable in [false, true] {
            let c = on_the_18th(&h, Interval::Day, now, unavailable).await;
            assert_eq!(c[0].close, dec!(105), "{unavailable}");
        }
    }

    #[tokio::test]
    async fn a_finished_minute_is_shown_and_kept_until_it_is_stored() {
        let store = Store::open_in_memory().unwrap();
        let h = service(Fake::new(vec![], 1), &store);
        feed(&h, "2026-12-18T03:50:10Z", dec!(120), 100);
        feed(&h, "2026-12-18T03:51:10Z", dec!(125), 107);
        let now = "2026-12-18T03:51:30Z";
        let shown = async || {
            let ones = on_the_18th(&h, Interval::Minutes(1), now, true).await;
            ones.iter().map(|c| c.close).collect::<Vec<_>>()
        };
        let both = [dec!(120), dec!(125)];
        // Finished, not stored yet.
        assert_eq!(shown().await, both);

        let rename = |sql: &str| store.with_conn(|c| Ok(c.execute_batch(sql)?)).unwrap();
        rename("ALTER TABLE candles RENAME TO away");
        h.save_finished().await;
        rename("ALTER TABLE away RENAME TO candles");
        assert_eq!(shown().await, both);
        assert_eq!(closes(&h, M1).await, []);

        h.save_finished().await;
        assert_eq!(closes(&h, M1).await, [dec!(120)]);
        assert!(h.inner.live().unsaved.is_empty());
        assert_eq!(shown().await, both);
    }

    #[tokio::test]
    async fn the_minute_being_built_stays_out_of_later_dates() {
        let store = Store::open_in_memory().unwrap();
        let h = service(Fake::new(vec![], 1), &store);
        feed(&h, "2026-12-18T05:01:00Z", dec!(120), 5);
        let now = utc("2026-12-18T05:01:10Z");
        let of = async |day: &str| {
            let from = day_start(M1, day.parse().unwrap());
            let range = (from, from + Duration::days(1));
            h.candles(&infy(), Interval::Minutes(1), range, now, false)
                .await
                .unwrap()
                .len()
        };
        assert_eq!((of("2026-12-18").await, of("2026-12-19").await), (1, 0));
    }

    #[tokio::test]
    async fn without_history_today_is_built_from_its_minutes() {
        let store = Store::open_in_memory().unwrap();
        let h = service(Fake::new(vec![], 1), &store);
        store
            .upsert_candles(&infy(), M1, &minutes(18, 5))
            .await
            .unwrap();
        feed(&h, "2026-12-18T03:50:10Z", dec!(120), 100);
        let now = "2026-12-18T03:50:30Z";
        let c = on_the_18th(&h, Interval::Day, now, true).await.remove(0);
        assert_eq!(c.time, utc("2026-12-18T00:00:00Z"));
        assert_eq!((c.open, c.high, c.close), (dec!(100), dec!(120), dec!(120)));
        assert_eq!(c.volume, 100);
    }

    #[test]
    fn a_minute_the_clock_finishes_is_sent_once() {
        let app = crate::live::Live::new(Arc::default());
        let mut feeds = app.subscribe();
        let mut live = Live::new(Arc::new(MarketHours::new(Calendar::nse())), app);
        // The day's last minute: no tick follows it.
        let t = tick("2026-12-18T09:59:30Z", dec!(100), 1);
        assert!(!live.push(&t, t.time));
        assert!(crate::live::tests::account(&mut feeds).is_empty());
        for _ in 0..2 {
            live.take_finished(utc("2026-12-18T10:01:00Z"));
        }
        let sent = crate::live::tests::account(&mut feeds);
        assert_eq!(sent.len(), 1);
        let start = utc("2026-12-18T09:59:00Z").timestamp();
        assert_eq!(sent[0]["candle"]["timestamp"], start);
    }

    #[tokio::test]
    async fn finished_minutes_from_the_bus_are_stored_and_sent() {
        let store = Store::open_in_memory().unwrap();
        let app = crate::live::Live::new(Arc::default());
        let mut feeds = app.subscribe();
        let h = heard_by(Fake::new(vec![], 1), &store, app);
        let bus = prism_feed::FeedBus::default();
        let builder = tokio::spawn(h.clone().build(bus.subscribe("candle builder")));
        let mut t = tick("2026-12-18T03:45:00Z", dec!(100), 1);
        for (at, ltp, volume) in [
            ("2026-12-18T03:45:00Z", dec!(100), 1),
            ("2026-12-18T03:46:00Z", dec!(101), 4),
            ("2026-12-18T03:46:30Z", dec!(99), 6),
            ("2026-12-18T03:47:00Z", dec!(100), 9),
        ] {
            (t.time, t.ltp, t.volume) = (utc(at), ltp, Some(volume));
            bus.publish(t.clone());
        }
        drop(bus);
        builder.await.unwrap();
        let all = h
            .stored(
                &infy(),
                M1,
                utc("2026-12-18T00:00:00Z"),
                utc("2026-12-19T00:00:00Z"),
            )
            .await
            .unwrap();
        // The first quote only set the volume.
        assert_eq!(all[0].time, utc("2026-12-18T03:46:00Z"));
        assert_eq!(
            (all[0].open, all[0].close, all[0].volume),
            (dec!(101), dec!(99), 5)
        );
        let sent = crate::live::tests::account(&mut feeds);
        assert_eq!(sent.len(), 1, "the forming one is not finished");
        assert_eq!(sent[0]["candle"], row(&all[0]));
        assert_eq!(sent[0]["replay"], false);
    }

    #[test]
    fn a_first_open_covers_60_days_or_5_years() {
        // 01:00 IST on the 24th is still the 23rd in UTC.
        let now = utc("2026-12-23T19:30:00Z");
        assert_eq!(window_start(M1, ist_date(now)), utc("2026-10-24T18:30:00Z"));
        assert_eq!(
            window_start(Timeframe::Day1, ist_date(now)),
            utc("2021-12-24T00:00:00Z")
        );
        assert_eq!(fetch_end(Timeframe::Day1, now), utc("2026-12-25T00:00:00Z"));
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

    #[tokio::test]
    async fn a_replay_older_than_the_default_range_is_still_shown() {
        // Tuesday 4 Mar 2025, long before the 60 days up to now.
        let open = utc("2025-03-04T03:45:00Z");
        let bars = [
            bar(open, dec!(100)),
            bar(open + Duration::minutes(1), dec!(101)),
        ];
        let store = Store::open_in_memory().unwrap();
        store.upsert_candles(&infy(), M1, &bars).await.unwrap();
        let mut st = crate::tests::state("k");
        st.history = service(Fake::new(vec![], 1), &store);
        st.replay = crate::replay::tests::on(&store);
        let speed = crate::replay::Speed::default();
        st.replay.start(&st.oms, infy(), None, speed).await.unwrap();
        st.replay.step().await.unwrap();
        let st = Arc::new(st);

        let times = async |query: &str| {
            let query = format!("symbol=INFY&exchange=NSE&interval=1m{query}");
            let (status, body) = get(st.clone(), "k", &query).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let rows = body["data"].as_array().unwrap().clone();
            rows.iter()
                .map(|r| r["timestamp"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(times("").await, [open.timestamp()]);
        // Dates that are asked for still hold.
        assert_eq!(times("&start_date=2025-03-05").await, Vec::<i64>::new());
    }

    #[tokio::test]
    async fn the_endpoint_checks_its_request() {
        let st = Arc::new(crate::tests::state("k"));
        let code = |key: &'static str, q: &'static str| {
            let st = st.clone();
            async move {
                let (status, body) = get(st, key, q).await;
                (status.as_u16(), body["code"].as_str().unwrap().to_owned())
            }
        };
        let infy = "symbol=INFY&exchange=NSE&interval=1m";
        assert_eq!(code("bad", infy).await, (401, "invalid_api_key".into()));
        assert_eq!(code("k", infy).await, (400, "unknown_symbol".into()));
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
    async fn an_expired_contracts_stored_candles_are_served_with_the_warning() {
        let store = Store::open_in_memory().unwrap();
        let key = InstrumentKey::new(Exchange::Nfo, "NIFTY24NOV26FUT");
        let bars = [
            bar(utc("2026-11-23T00:00:00Z"), dec!(24000.50)),
            bar(utc("2026-11-24T00:00:00Z"), dec!(24100)),
        ];
        store
            .upsert_candles(&key, Timeframe::Day1, &bars)
            .await
            .unwrap();
        let mut st = crate::tests::state("k");
        st.history = service(Fake::new(vec![], 1), &store);
        let q = "symbol=nifty24nov26fut&exchange=NFO&interval=D&start_date=2026-11-01&end_date=2026-11-23";
        let (status, body) = get(Arc::new(st), "k", q).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["warning"], UNAVAILABLE);
        assert_eq!(body["filling"], false);
        assert_eq!(
            body["data"],
            json!([{
                "timestamp": 1795392000, "open": "100", "high": "110",
                "low": "90", "close": "24000.50", "volume": 10,
            }])
        );
    }
}

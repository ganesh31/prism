//! The first price of the stocks the app asks for (docs/SPEC.md, Nuvama
//! data and history store, Live ticks). Nuvama's feed is silent about a
//! symbol until its quote changes, so the prices are asked for once, and the
//! feed goes on from there. They are only shown: they reach the app, never
//! the feed bus, so they fill no order and build no candle.

use crate::live::Live;
use prism_broker::{BrokerError, BrokerResult};
use prism_core::{Exchange, InstrumentKey, Tick};
use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};

/// The symbols of one list become wanted one after another: time for all of
/// them to go into one request.
const GATHER: Duration = Duration::from_millis(50);
/// After a request that failed, doubling each time up to the longest.
const FIRST_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Asks for the prices of NSE stocks when the app first wants them, wants
/// them again, or after a new login. `session` is the login in use; `prices`
/// makes one request, and gives those it can. While the network fails it
/// goes on asking: after the close the feed would never fill the gap.
pub async fn run<S, P>(
    live: Live,
    session: impl Fn() -> Option<S>,
    prices: impl Fn(Vec<InstrumentKey>) -> P + Clone + Send + 'static,
) where
    S: PartialEq,
    P: Future<Output = BrokerResult<Vec<Tick>>> + Send + 'static,
{
    let mut wanted = live.wanted_changes();
    let mut second = interval(Duration::from_secs(1));
    second.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut asked = HashSet::new();
    let mut asked_with = None;
    // Dropped, and so stopped, at a new login.
    let mut asking = JoinSet::new();
    let (mut backoff, mut not_before) = (FIRST_BACKOFF, Instant::now());
    loop {
        tokio::select! {
            // You opened a list: worth a try at once.
            Ok(()) = wanted.changed() => not_before = Instant::now(),
            _ = second.tick() => {}
            Some(done) = asking.join_next() => {
                let failed: Vec<InstrumentKey> = done.unwrap_or_default();
                if failed.is_empty() {
                    backoff = FIRST_BACKOFF;
                } else {
                    failed.iter().for_each(|key| {
                        asked.remove(key);
                    });
                    not_before = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                continue;
            }
        }
        sleep(GATHER).await;
        let now = session();
        if now != asked_with {
            asked.clear();
            asking = JoinSet::new();
            asked_with = now;
            (backoff, not_before) = (FIRST_BACKOFF, Instant::now());
        }
        if asked_with.is_none() || Instant::now() < not_before {
            continue;
        }
        let want: HashSet<_> = live.wanted().into_iter().collect();
        asked.retain(|key| want.contains(key));
        let new: Vec<_> = want
            .into_iter()
            .filter(|key| key.exchange == Exchange::Nse && !asked.contains(key))
            .collect();
        if !new.is_empty() {
            asked.extend(new.iter().cloned());
            asking.spawn(ask(live.clone(), new, prices.clone()));
        }
    }
}

/// The symbols to ask for again: none, unless the network failed.
async fn ask<P>(
    live: Live,
    keys: Vec<InstrumentKey>,
    prices: impl Fn(Vec<InstrumentKey>) -> P,
) -> Vec<InstrumentKey>
where
    P: Future<Output = BrokerResult<Vec<Tick>>>,
{
    match prices(keys.clone()).await {
        Ok(ticks) => ticks.into_iter().for_each(|tick| live.opening(tick)),
        Err(error @ (BrokerError::Network(_) | BrokerError::RateLimited)) => {
            tracing::warn!(%error, "no first prices yet; trying again");
            return keys;
        }
        Err(error) => {
            tracing::warn!(%error, "no first prices; each stock shows with its next live one");
        }
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::{nse, tick, ticks};
    use rust_decimal_macros::dec;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// Gives every stock but SMALLCO the price 100, after `failures`.
    struct Nuvama {
        /// The symbols of each request, sorted.
        asked: Mutex<Vec<Vec<String>>>,
        failures: Mutex<Vec<BrokerError>>,
        /// 0 for none.
        session: AtomicU64,
    }

    impl Nuvama {
        fn start(live: &Live, session: u64, failures: Vec<BrokerError>) -> Arc<Self> {
            let nuvama = Arc::new(Self {
                asked: Mutex::default(),
                failures: Mutex::new(failures),
                session: AtomicU64::new(session),
            });
            let (n, p) = (nuvama.clone(), nuvama.clone());
            tokio::spawn(run(
                live.clone(),
                move || Some(n.session.load(Ordering::Relaxed)).filter(|s| *s > 0),
                move |keys| {
                    let answer = p.answer(keys);
                    async move { answer }
                },
            ));
            nuvama
        }

        fn answer(&self, keys: Vec<InstrumentKey>) -> BrokerResult<Vec<Tick>> {
            let mut symbols: Vec<_> = keys.into_iter().map(|k| k.symbol).collect();
            symbols.sort();
            self.asked.lock().unwrap().push(symbols.clone());
            if let Some(e) = self.failures.lock().unwrap().pop() {
                return Err(e);
            }
            let known = symbols.iter().filter(|s| *s != "SMALLCO");
            Ok(known.map(|s| tick(s, dec!(100))).collect())
        }

        fn asked(&self) -> Vec<Vec<String>> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    async fn soon() {
        sleep(Duration::from_millis(1500)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_is_asked_for_in_one_request() {
        let live = Live::new(Arc::default());
        let mut feeds = live.subscribe();
        let nuvama = Nuvama::start(&live, 1, vec![]);
        let mut hold = live.hold();
        for symbol in ["TCS", "SMALLCO", "INFY"] {
            hold.add(nse(symbol));
            tokio::task::yield_now().await;
        }
        soon().await;
        assert_eq!(nuvama.asked(), [["INFY", "SMALLCO", "TCS"]]);
        let known = ["INFY", "TCS"].map(|symbol| (symbol.to_owned(), "100".to_owned()));
        assert_eq!(ticks(&mut feeds), known);

        hold.add(nse("SBIN"));
        soon().await;
        assert_eq!(nuvama.asked(), [["SBIN"]], "only the new one");

        hold.remove(&nse("TCS"));
        soon().await;
        hold.add(nse("TCS"));
        soon().await;
        assert_eq!(nuvama.asked(), [["TCS"]], "its price may have moved since");
    }

    #[tokio::test(start_paused = true)]
    async fn futures_and_indices_wait_for_the_feed() {
        let live = Live::new(Arc::default());
        let nuvama = Nuvama::start(&live, 1, vec![]);
        let mut hold = live.hold();
        hold.add(InstrumentKey::new(Exchange::Nfo, "NIFTY25JAN27FUT"));
        hold.add(InstrumentKey::new(Exchange::NseIndex, "NIFTY"));
        soon().await;
        assert!(nuvama.asked().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn every_stock_is_asked_for_at_a_login() {
        let live = Live::new(Arc::default());
        let nuvama = Nuvama::start(&live, 0, vec![]);
        let mut hold = live.hold();
        hold.add(nse("INFY"));
        soon().await;
        assert!(nuvama.asked().is_empty(), "nobody is logged in");
        for session in [1, 2] {
            nuvama.session.store(session, Ordering::Relaxed);
            soon().await;
            assert_eq!(nuvama.asked(), [["INFY"]]);
        }
    }

    fn down(times: usize) -> Vec<BrokerError> {
        let down = || BrokerError::Network("down".into());
        std::iter::repeat_with(down).take(times).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_network_that_is_down_is_tried_until_it_is_back() {
        let live = Live::new(Arc::default());
        let mut feeds = live.subscribe();
        let nuvama = Nuvama::start(&live, 1, down(12));
        let mut hold = live.hold();
        hold.add(nse("INFY"));
        sleep(Duration::from_secs(5 * 60)).await;
        let tries = nuvama.asked().len();
        assert!((7..=10).contains(&tries), "less and less often: {tries}");
        assert!(ticks(&mut feeds).is_empty());

        // A list opened meanwhile does not wait for the next try.
        hold.add(nse("TCS"));
        soon().await;
        assert_eq!(nuvama.asked(), [["INFY", "TCS"]]);

        sleep(Duration::from_secs(5 * 60)).await;
        let both = ["INFY", "TCS"].map(|symbol| (symbol.to_owned(), "100".to_owned()));
        assert_eq!(ticks(&mut feeds), both);
        nuvama.asked();
        sleep(Duration::from_secs(5 * 60)).await;
        assert!(nuvama.asked().is_empty(), "it has them");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_not_tried_again() {
        let live = Live::new(Arc::default());
        let nuvama = Nuvama::start(&live, 1, vec![BrokerError::Rejected("no".into())]);
        let mut hold = live.hold();
        hold.add(nse("INFY"));
        sleep(Duration::from_secs(5 * 60)).await;
        assert_eq!(nuvama.asked().len(), 1);
    }
}

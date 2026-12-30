//! Tells the app what changes at the broker orders go to: orders, positions
//! and their P&L; and risk events and the engine's status (docs/SPEC.md,
//! Engine API, WebSocket).
//!
//! The broker's order book is the record (docs/adr/0004), so a change is
//! found by reading the book again and comparing it with the last one read.
//! That one is kept in memory only.

use crate::{AppState, Shared};
use prism_broker::BrokerPlugin;
use prism_broker_nuvama::FeedStatus;
use prism_core::OrderUpdate;
use prism_oms::{OrderRow, Positions, RiskEvent};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout};

/// How often positions are read while nothing trades.
const REFRESH: Duration = Duration::from_secs(15);
/// After a book that could not be read.
const RETRY: Duration = Duration::from_secs(2);
/// How long the app may wait to hear of a switch.
const FIRST_READ: Duration = Duration::from_secs(1);

/// The orders of `now` that are new or not as in `last`; all of them
/// without one.
fn changed<'a>(last: Option<&[OrderRow]>, now: &'a [OrderRow]) -> Vec<&'a OrderRow> {
    let last = last.unwrap_or_default().iter();
    let known: HashMap<_, _> = last.map(|r| (&r.order.broker_order_id, r)).collect();
    now.iter()
        .filter(|r| known.get(&r.order.broker_order_id) != Some(r))
        .collect()
}

/// The broker being followed, and the number of its books.
type Followed = (&'static str, u64);

/// Runs for the life of the engine. The parts wait for each other only
/// where they say so: a broker slow to answer does not hold up the rest.
pub async fn run(st: Shared) {
    let (events, statuses) = (st.oms.risk_events(), Statuses::default());
    tokio::join!(
        follow_route(&st, &statuses),
        send_risks(&st, events),
        statuses.watch(&st)
    );
}

async fn send_risks(st: &AppState, mut events: broadcast::Receiver<RiskEvent>) {
    loop {
        let message = match events.recv().await {
            Ok(RiskEvent::KillSwitch(switch)) => json!({
                "type": "risk",
                "event": "kill_switch",
                "halted": switch.halted,
                "halts": switch.halts,
            }),
            Ok(RiskEvent::Limit {
                exceeded,
                instrument,
                message,
            }) => json!({
                "type": "risk",
                "event": "limit",
                "limit": exceeded.limit,
                "value": exceeded.value.normalize().to_string(),
                "cap": exceeded.cap.normalize().to_string(),
                "instrument": instrument,
                "message": message,
            }),
            Err(RecvError::Lagged(missed)) => {
                tracing::warn!(
                    missed,
                    "risk events came faster than they could be sent; closing the app's connections"
                );
                st.live.lost();
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        st.live.account(&message);
    }
}

fn status(st: &AppState, (broker, books): Followed) -> Value {
    let feed = match st.nuvama.feed_status() {
        FeedStatus::Idle => "idle",
        FeedStatus::Connected => "connected",
        FeedStatus::Reconnecting => "reconnecting",
    };
    let session = |plugin: &Arc<dyn BrokerPlugin>| {
        let session = crate::brokers::session(plugin.session_status());
        json!({ "broker": plugin.id(), "session": session })
    };
    let choice = st.choice.borrow().clone();
    let switch = st.oms.kill_switch();
    json!({
        "type": "status",
        "feed": feed,
        "orders_to": broker,
        "active": choice.active,
        "paper_mode": choice.paper_mode,
        "books": books,
        "halted": switch.halted,
        "halts": switch.halts,
        "replay": st.replay.summary(),
        "brokers": st.brokers.all().iter().map(session).collect::<Vec<_>>(),
        "symbols": {
            "count": st.symbols.current().len(),
            "downloaded_at": st.symbol_health.downloaded_at(),
            "error": st.symbol_health.error(),
        },
        "watchlists": st.watchlists.get(),
    })
}

/// The status last sent, and the broker it is about.
#[derive(Default)]
struct Statuses(Mutex<(Option<Followed>, Option<Value>)>);

impl Statuses {
    /// Sends the status if it changed; `followed` is a new broker.
    fn send(&self, st: &AppState, followed: Option<Followed>) {
        // Held while it is sent, so an older one never comes last.
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (broker, last) = &mut *guard;
        *broker = followed.or(*broker);
        // Between a switch and its own status, one would be half old.
        let current = *st.oms.route_changes().borrow();
        let now = broker.filter(|&(_, books)| books == current);
        let now = now.map(|broker| status(st, broker));
        if let Some(now) = now.filter(|now| last.as_ref() != Some(now)) {
            st.live.status(&now);
            *last = Some(now);
        }
    }

    /// Looks at everything each second.
    async fn watch(&self, st: &AppState) {
        let mut second = interval(Duration::from_secs(1));
        second.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            second.tick().await;
            self.send(st, None);
        }
    }
}

/// Follows the broker orders go to.
async fn follow_route(st: &AppState, statuses: &Statuses) {
    let mut routes = st.oms.route_changes();
    loop {
        let books = *routes.borrow_and_update();
        // Before the book is read, so no change falls between.
        let (broker, updates) = st.oms.order_updates();
        tokio::select! {
            biased;
            // Ends a read the old broker has not answered, too.
            _ = routes.changed() => {}
            () = follow(st, (broker, books), updates, statuses) => {}
        }
    }
}

/// Follows one broker, or one replay, until dropped or no longer in use.
async fn follow(
    st: &AppState,
    (broker, books): Followed,
    mut updates: broadcast::Receiver<OrderUpdate>,
    statuses: &Statuses,
) {
    let routes = st.oms.route_changes();
    // A switch can fall between a read and the news of it. What was read may
    // then be the new broker's, whose status goes first.
    let switched = || *routes.borrow() != books;
    // Without it the next change sends the whole book.
    let first = timeout(FIRST_READ, st.oms.orders()).await;
    let mut last = first.ok().and_then(Result::ok).map(|book| book.rows);
    if switched() {
        return;
    }
    // Before anything else about this broker. The app then reads the books,
    // so it has all of `last`.
    statuses.send(st, Some((broker, books)));

    let mut open = true;
    // When to read the order book, if something changed.
    let mut orders_due = None;
    let mut failing = false;
    let mut positions_due = Instant::now();
    let mut held: Option<Positions> = None;
    let mut sent: Option<Positions> = None;
    let mut second = interval(Duration::from_secs(1));
    second.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = sleep_until(orders_due.unwrap_or_else(Instant::now)), if orders_due.is_some() => {
                match st.oms.orders().await {
                    _ if switched() => return,
                    Ok(book) => {
                        for order in changed(last.as_deref(), &book.rows) {
                            st.live.account(&json!({ "type": "order", "data": order }));
                        }
                        last = Some(book.rows);
                        orders_due = None;
                        failing = false;
                        positions_due = Instant::now();
                    }
                    Err(e) => {
                        if !std::mem::replace(&mut failing, true) {
                            tracing::warn!(broker, error = %e, "an order changed, but the order book can't be read; trying again");
                        }
                        orders_due = Some(Instant::now() + RETRY);
                    }
                }
            }
            update = updates.recv(), if open => {
                if matches!(update, Err(RecvError::Closed)) {
                    open = false;
                    continue;
                }
                // One read covers all that wait.
                while matches!(updates.try_recv(), Ok(_) | Err(TryRecvError::Lagged(_))) {}
                // An app that connects later reads the book itself.
                if st.live.clients() > 0 {
                    orders_due.get_or_insert_with(Instant::now);
                }
            }
            _ = second.tick() => {
                if st.live.clients() == 0 {
                    (held, sent) = (None, None);
                    positions_due = Instant::now();
                    continue;
                }
                let mut read = None;
                if Instant::now() >= positions_due {
                    read = st.oms.positions().await.ok();
                    let wait = if read.is_some() { REFRESH } else { RETRY };
                    positions_due = Instant::now() + wait;
                }
                held = read.or_else(|| st.oms.revalue(held.as_ref()?));
                if switched() {
                    return;
                }
                if let Some(book) = &held
                    && held != sent
                {
                    st.live.account(&json!({
                        "type": "position",
                        "broker": book.broker,
                        "data": book.rows,
                        "total": book.total,
                    }));
                    sent = held.clone();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppState;
    use crate::feed::tests::{Fake, order, position};
    use crate::live::Feeds;
    use crate::live::tests::account;
    use crate::tests::state;
    use prism_broker::{BrokerPlugin, Registry, SessionStatus};
    use prism_core::{BrokerOrder, BrokerOrderId, InstrumentKey, OrderStatus, OrderUpdate};
    use prism_feed::LastPrice;
    use prism_oms::{Oms, ReplayRoute, RiskLimits};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::time::sleep;

    struct Price(Mutex<Decimal>);

    impl LastPrice for Price {
        fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
            Some(*self.0.lock().unwrap())
        }
    }

    struct Desk {
        st: Shared,
        broker: Arc<Fake>,
        price: Arc<Price>,
        feeds: Feeds,
    }

    /// An engine whose orders go to `broker`, with one connection.
    async fn follow(broker: Arc<Fake>) -> Desk {
        let price = Arc::new(Price(Mutex::new(dec!(100))));
        let oms = Oms::new(broker.clone(), RiskLimits::default()).with_prices(price.clone());
        let st = Arc::new(AppState {
            oms,
            ..state("key")
        });
        let feeds = st.live.subscribe();
        tokio::spawn(run(st.clone()));
        soon().await;
        Desk {
            st,
            broker,
            price,
            feeds,
        }
    }

    async fn soon() {
        sleep(Duration::from_millis(10)).await;
    }

    impl Desk {
        /// The messages of one `type` since the last call; the others go.
        fn heard(&mut self, kind: &str) -> Vec<Value> {
            let mut all = account(&mut self.feeds);
            all.retain(|m| m["type"] == kind);
            all
        }

        async fn replay(&self, broker: Arc<Fake>) {
            let quiet = self.st.oms.quiesce().await.unwrap();
            let route = ReplayRoute {
                broker,
                prices: self.price.clone(),
                instrument: InstrumentKey::new(prism_core::Exchange::Nse, "INFY"),
            };
            self.st.oms.start_replay(&quiet, route);
        }
    }

    /// Changes the broker's orders without a word.
    fn edit(broker: &Fake, change: impl FnOnce(&mut Vec<BrokerOrder>)) {
        change(&mut broker.book.lock().unwrap().as_mut().unwrap().0);
    }

    fn announce(broker: &Fake) {
        let update = OrderUpdate {
            broker_order_id: BrokerOrderId("any".into()),
            tag: None,
            status: OrderStatus::Open,
            filled_quantity: 0,
            average_price: None,
            reason: None,
            time: chrono::DateTime::UNIX_EPOCH,
        };
        // Nobody follows a broker orders no longer go to.
        let _ = broker.updates.send(update);
    }

    fn open(symbol: &str) -> BrokerOrder {
        order(symbol, OrderStatus::Open)
    }

    /// Order ids are the symbols.
    fn ids(messages: &[Value]) -> Vec<&str> {
        let id = |m| -> &str {
            Value::as_str(&Value::get(m, "data").unwrap()["broker_order_id"]).unwrap()
        };
        messages.iter().map(id).collect()
    }

    #[test]
    fn only_changed_orders_are_sent() {
        let row = |order| OrderRow {
            broker: "first",
            order,
        };
        let last = [row(open("INFY")), row(open("TCS"))];
        let filled = row(order("TCS", OrderStatus::Complete));
        let now = [row(open("INFY")), filled.clone(), row(open("SBIN"))];
        assert_eq!(changed(Some(&last), &now), [&filled, &now[2]]);
        assert_eq!(changed(Some(&now), &now), Vec::<&OrderRow>::new());
        assert_eq!(changed(None, &now).len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_order_is_sent_whole_when_placed_changed_and_filled() {
        let mut desk = follow(Fake::new("first", vec![open("TCS")], vec![])).await;
        assert!(desk.heard("order").is_empty(), "the app reads these itself");
        edit(&desk.broker, |o| o.push(open("INFY")));
        announce(&desk.broker);
        soon().await;
        let book = desk.st.oms.orders().await.unwrap();
        let sent = json!({ "type": "order", "data": book.rows[1] });
        assert_eq!(desk.heard("order"), [sent]);

        edit(&desk.broker, |o| o[1].request.price = Some(dec!(101.5)));
        announce(&desk.broker);
        soon().await;
        let sent = desk.heard("order");
        assert_eq!(sent[0]["data"]["request"]["price"], "101.5");

        edit(&desk.broker, |o| o[1].status = OrderStatus::Complete);
        announce(&desk.broker);
        soon().await;
        let sent = desk.heard("order");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["data"]["status"], "complete");
        // A word about nothing new.
        announce(&desk.broker);
        soon().await;
        assert!(desk.heard("order").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_reads_the_book_once() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        let before = desk.broker.reads[0].load(Ordering::Relaxed);
        edit(&desk.broker, |o| o.push(open("INFY")));
        // More than the broker's channel holds.
        (0..40).for_each(|_| announce(&desk.broker));
        soon().await;
        let after = desk.broker.reads[0].load(Ordering::Relaxed);
        assert_eq!(after - before, 1);
        assert_eq!(ids(&desk.heard("order")), ["INFY"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_book_is_read_again() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        let book = desk.broker.book.lock().unwrap().take();
        announce(&desk.broker);
        soon().await;
        assert!(desk.heard("order").is_empty());
        *desk.broker.book.lock().unwrap() = book;
        edit(&desk.broker, |o| o.push(open("INFY")));
        sleep(Duration::from_secs(2)).await;
        assert_eq!(ids(&desk.heard("order")), ["INFY"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_switch_follows_the_new_broker() {
        let mut desk = follow(Fake::new("first", vec![open("TCS")], vec![])).await;
        let first = desk.heard("status");
        assert_eq!(first.last().unwrap()["orders_to"], "first");
        let other = Fake::new("other", vec![open("SBIN")], vec![]);
        desk.replay(other.clone()).await;
        soon().await;
        let status = desk.heard("status");
        assert_eq!(status.last().unwrap()["orders_to"], "other");
        assert_ne!(status.last().unwrap()["books"], first[0]["books"]);

        edit(&desk.broker, |o| o.push(open("INFY")));
        announce(&desk.broker);
        edit(&other, |o| o.push(open("WIPRO")));
        announce(&other);
        soon().await;
        let sent = desk.heard("order");
        assert_eq!(ids(&sent), ["WIPRO"]);
        assert_eq!(sent[0]["data"]["broker"], "other");

        // Another replay: the same name, another book.
        desk.replay(Fake::new("other", vec![], vec![])).await;
        soon().await;
        let again = desk.heard("status");
        assert_eq!(again.last().unwrap()["orders_to"], "other");
        assert_ne!(
            again.last().unwrap()["books"],
            status.last().unwrap()["books"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_switch_is_told_before_the_new_brokers_positions() {
        let first = Fake::new("first", vec![], vec![position("INFY", 5)]);
        let mut desk = follow(first).await;
        sleep(Duration::from_secs(1)).await;
        account(&mut desk.feeds);
        let other = Fake::new("other", vec![], vec![position("TCS", 1)]);
        desk.replay(other).await;
        sleep(Duration::from_secs(1)).await;
        let sent = account(&mut desk.feeds);
        let at = |kind: &str, broker: &str| {
            let is = |m: &Value| m["type"] == kind && m[broker] == "other";
            sent.iter().position(is).unwrap()
        };
        assert!(
            at("status", "orders_to") < at("position", "broker"),
            "{sent:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lost_risk_events_close_every_connection() {
        let st = Arc::new(state("key"));
        let mut app = crate::ws::tests::App::connect(&st, 200);
        tokio::spawn(run(st.clone()));
        soon().await;
        // More than the OMS holds, before they can be sent on.
        for _ in 0..40 {
            st.oms.halt();
            st.oms.resume();
        }
        let closed = loop {
            if let axum::extract::ws::Message::Close(frame) = app.message().await.unwrap() {
                break frame.unwrap();
            }
        };
        assert_eq!(closed.code, axum::extract::ws::close_code::AGAIN);
        app.served.await.unwrap();
        assert_eq!(st.live.clients(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_order_changed_during_a_switch_is_not_lost() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        let other = Fake::new("other", vec![open("SBIN")], vec![]);
        // Its book can't be read while the switch is followed.
        let book = other.book.lock().unwrap().take();
        desk.replay(other.clone()).await;
        soon().await;
        let status = desk.heard("status");
        assert_eq!(status.last().unwrap()["orders_to"], "other");
        *other.book.lock().unwrap() = book;
        edit(&other, |o| o[0].status = OrderStatus::Complete);
        announce(&other);
        soon().await;
        assert_eq!(ids(&desk.heard("order")), ["SBIN"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_order_changed_while_the_new_book_is_on_its_way_is_not_lost() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        let other = Fake::new("other", vec![open("SBIN")], vec![]);
        *other.slow.lock().unwrap() = Duration::from_millis(500);
        desk.replay(other.clone()).await;
        soon().await;
        // The answer under way does not have this.
        edit(&other, |o| o[0].status = OrderStatus::Complete);
        announce(&other);
        *other.slow.lock().unwrap() = Duration::ZERO;
        sleep(Duration::from_secs(1)).await;
        let sent = desk.heard("order");
        assert_eq!(ids(&sent), ["SBIN"]);
        assert_eq!(sent[0]["data"]["status"], "complete");
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_broker_that_hangs_is_named_within_a_second() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        let other = Fake::new("other", vec![], vec![]);
        other.stalled.store(true, Ordering::Relaxed);
        desk.heard("status");
        desk.replay(other).await;
        desk.st.oms.halt();
        sleep(Duration::from_millis(1100)).await;
        let status = desk.heard("status");
        let old = status.iter().any(|m| m["orders_to"] == "first");
        assert!(!old, "none is half old: {status:?}");
        assert_eq!(status.last().unwrap()["orders_to"], "other");
    }

    #[tokio::test(start_paused = true)]
    async fn a_broker_that_hangs_does_not_hold_up_a_switch() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        desk.broker.stalled.store(true, Ordering::Relaxed);
        announce(&desk.broker);
        soon().await;
        desk.replay(Fake::new("other", vec![], vec![])).await;
        soon().await;
        let status = desk.heard("status");
        assert_eq!(status.last().unwrap()["orders_to"], "other");
    }

    #[tokio::test(start_paused = true)]
    async fn pnl_follows_the_price_once_a_second() {
        let mut desk = follow(Fake::new("first", vec![], vec![position("INFY", 5)])).await;
        sleep(Duration::from_secs(1)).await;
        assert_eq!(desk.heard("position").len(), 1);
        for i in 1..=5 {
            *desk.price.0.lock().unwrap() = Decimal::from(100 + i);
            sleep(Duration::from_millis(100)).await;
        }
        sleep(Duration::from_millis(500)).await;
        let sent = desk.heard("position");
        let book = desk.st.oms.positions().await.unwrap();
        let expected = json!({
            "type": "position",
            "broker": "first",
            "data": book.rows,
            "total": book.total,
        });
        assert_eq!(sent, [expected]);
        assert_eq!(sent[0]["total"]["pnl"], "25");
        sleep(Duration::from_secs(5)).await;
        assert!(desk.heard("position").is_empty(), "nothing changed");
    }

    #[tokio::test(start_paused = true)]
    async fn positions_are_read_after_an_order_and_every_15_s_while_a_client_is_connected() {
        let mut desk = follow(Fake::new("first", vec![], vec![position("INFY", 5)])).await;
        let reads = |d: &Desk| d.broker.reads[1].load(Ordering::Relaxed);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(reads(&desk), 1);
        sleep(Duration::from_secs(13)).await;
        assert_eq!(reads(&desk), 1);
        sleep(Duration::from_secs(2)).await;
        assert_eq!(reads(&desk), 2);

        desk.heard("position");
        edit(&desk.broker, |o| o.push(open("INFY")));
        desk.broker.book.lock().unwrap().as_mut().unwrap().1 = vec![position("INFY", 6)];
        announce(&desk.broker);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(reads(&desk), 3);
        assert_eq!(desk.heard("position")[0]["data"][0]["net_quantity"], 6);

        // Nobody listens: nothing is read, orders included.
        desk.feeds = crate::live::Live::new(Arc::default()).subscribe();
        let before = desk.broker.reads[0].load(Ordering::Relaxed);
        announce(&desk.broker);
        sleep(Duration::from_secs(60)).await;
        assert_eq!(reads(&desk), 3);
        assert_eq!(desk.broker.reads[0].load(Ordering::Relaxed), before);
        // A new connection gets them at once.
        desk.feeds = desk.st.live.subscribe();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(desk.heard("position").len(), 1);
    }

    /// A broker whose session the test sets.
    struct Login(prism_broker::SessionFlag);

    impl BrokerPlugin for Login {
        fn id(&self) -> &'static str {
            "login"
        }
        fn display_name(&self) -> &'static str {
            "Login"
        }
        fn capabilities(&self) -> prism_broker::Capabilities {
            Default::default()
        }
        fn session_status(&self) -> SessionStatus {
            self.0.get()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn risk_events_reach_every_client() {
        let mut desk = follow(Fake::new("first", vec![], vec![])).await;
        let limits = RiskLimits {
            max_order_value: dec!(1000.50),
            ..RiskLimits::default()
        };
        desk.st.oms.set_limits(limits);
        desk.st.oms.halt();
        desk.st.oms.resume();
        let over = open("INFY").request;
        let over = prism_core::OrderRequest {
            quantity: 11,
            ..over
        };
        let refused = desk.st.oms.submit(&over, None).await.unwrap_err();
        soon().await;
        let kill =
            |on: bool| json!({ "type": "risk", "event": "kill_switch", "halted": on, "halts": 1 });
        let limit = json!({
            "type": "risk",
            "event": "limit",
            "limit": "max_order_value",
            "value": "1100",
            "cap": "1000.5",
            "instrument": { "exchange": "NSE", "symbol": "INFY" },
            "message": refused.to_string(),
        });
        assert_eq!(desk.heard("risk"), [kill(true), kill(false), limit]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_choice_that_moves_no_orders_is_still_sent() {
        let st = Arc::new(state("key"));
        let mut feeds = st.live.subscribe();
        tokio::spawn(run(st.clone()));
        sleep(Duration::from_secs(2)).await;
        let mut statuses = || {
            let mut all = account(&mut feeds);
            all.retain(|m| m["type"] == "status");
            all
        };
        let before = statuses().pop().unwrap();
        assert_eq!(before["orders_to"], "paper");
        assert_eq!(before["paper_mode"], false);

        let mut active = st.active.lock().await;
        let change = prism_oms::BrokerChange {
            active: None,
            paper_mode: Some(true),
        };
        let next = active.check(&change).unwrap();
        active.set(next, &st.oms).unwrap();
        // Sent although a switch still holds the lock.
        sleep(Duration::from_secs(2)).await;
        let sent = statuses();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["paper_mode"], true);
        assert_eq!(sent[0]["books"], before["books"]);
    }

    #[tokio::test(start_paused = true)]
    async fn status_is_sent_only_when_it_changes() {
        let broker = Fake::new("first", vec![], vec![]);
        let session = prism_broker::SessionFlag::new(SessionStatus::LoggedIn);
        let st = Arc::new(AppState {
            oms: Oms::new(broker, RiskLimits::default()),
            brokers: Registry::new(vec![Arc::new(Login(session.clone()))]),
            replay: crate::replay::tests::stored().await,
            ..state("key")
        });
        let mut feeds = st.live.subscribe();
        tokio::spawn(run(st.clone()));
        // All of them since the last call: two seconds is time enough.
        let mut next = async || {
            sleep(Duration::from_secs(2)).await;
            let mut all = account(&mut feeds);
            all.retain(|m| m["type"] == "status");
            assert!(all.len() <= 1, "{all:?}");
            all.pop()
        };
        let expected = json!({
            "type": "status",
            "feed": "idle",
            "orders_to": "first",
            "active": null,
            "paper_mode": false,
            "books": 0,
            "halted": false,
            "halts": 0,
            "replay": { "state": "off" },
            "brokers": [{ "broker": "login", "session": "logged_in" }],
            "symbols": { "count": 0, "downloaded_at": null, "error": null },
            "watchlists": 0,
        });
        // Exactly these, so no session or key can slip in.
        assert_eq!(next().await, Some(expected));
        assert_eq!(next().await, None);

        st.oms.halt();
        assert_eq!(next().await.unwrap()["halted"], true);
        st.oms.halt();
        assert_eq!(next().await.unwrap()["halts"], 2);
        session.set(SessionStatus::Expired);
        assert_eq!(next().await.unwrap()["brokers"][0]["session"], "expired");
        st.symbol_health.note(&Err(anyhow::anyhow!("no answer")));
        assert_eq!(next().await.unwrap()["symbols"]["error"], "no answer");

        let infy = open("INFY").request.instrument;
        let start = st.replay.start(&st.oms, infy, None, Default::default());
        start.await.unwrap();
        let playing = next().await.unwrap();
        let replay = json!({
            "state": "playing",
            "instrument": { "exchange": "NSE", "symbol": "INFY" },
            "date": "2026-12-23",
            "speed": 1,
        });
        assert_eq!(playing["replay"], replay);
        assert_eq!(playing["orders_to"], "replay");
        // Its ticks change nothing here.
        assert_eq!(next().await, None);
        st.replay.step().await.unwrap();
        assert_eq!(next().await.unwrap()["replay"]["state"], "paused");
        st.replay.stop(&st.oms).unwrap();
        let after = next().await.unwrap();
        assert_eq!(
            (&after["replay"]["state"], &after["orders_to"]),
            (&json!("off"), &json!("first"))
        );
        assert!(st.live.last_status().is_some());
    }
}

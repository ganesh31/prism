//! The paper broker's book: its orders, its positions, and every rule for
//! what happens to them. It does no I/O and reads no clock: ticks and times
//! are handed to it.
//!
//! What it refuses and what closes by itself (square-off, expiry, and both
//! after time spent off) are ported from OpenAlgo's sandbox (AGPL-3.0,
//! <https://github.com/marketcalls/openalgo>, commit cc07ae8):
//! `sandbox/order_manager.py`, `squareoff_manager.py`, `position_manager.py`
//! and `catch_up_processor.py`. When an order fills is Prism's own, and
//! stricter (docs/SPEC.md, Paper broker).

use super::hours::{DayTimes, PaperHours, paper_day};
use chrono::{DateTime, NaiveDate, Utc};
use prism_broker::{BrokerError, BrokerResult};
use prism_core::{
    BrokerOrder, BrokerOrderId, Exchange, InstrumentKey, OrderRequest, OrderStatus, OrderTag,
    OrderType, Position, Product, Side, Tick, Validity, ist_date,
};
use prism_feed::{FRESH_FOR, GRACE};
use prism_store::{PaperOrder, PaperPosition};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};

/// The strategy on the order that closes an MIS position.
pub(super) const SQUARE_OFF: &str = "AUTO_SQUARE_OFF";
/// The strategy on the order that closes a position in an expired contract.
pub(super) const SETTLEMENT: &str = "EXPIRY_SETTLEMENT";

/// A position is one instrument held under one product.
pub(super) type PositionKey = (InstrumentKey, Product);

#[derive(Debug, Clone)]
struct Entry {
    row: PaperOrder,
    /// The last tick published when it was placed, modified or triggered:
    /// only later ones count for it.
    after: u64,
    /// When it was placed, modified or loaded. Subscribing repeats the last
    /// trade, however old: one from well before this does not count.
    since: DateTime<Utc>,
}

impl Entry {
    fn is_open(&self) -> bool {
        !self.row.order.status.is_final()
    }

    fn req(&self) -> &OrderRequest {
        &self.row.order.request
    }

    /// Made by Prism to close a position; every other order has a tag.
    fn is_own(&self) -> bool {
        self.row.order.tag.is_none()
    }

    fn cancel(&mut self, why: Option<&str>, at: DateTime<Utc>) {
        self.row.order.status = OrderStatus::Cancelled;
        self.row.order.reason = why.map(Into::into);
        self.row.changed = at;
    }
}

/// What a call changed. The caller saves these rows and announces the
/// orders.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Changed {
    pub orders: Vec<BrokerOrderId>,
    pub positions: Vec<PositionKey>,
}

#[derive(Clone)]
pub(super) struct Book {
    hours: PaperHours,
    /// In the order they were placed, which is the order they fill in.
    orders: Vec<Entry>,
    positions: HashMap<PositionKey, PaperPosition>,
    /// Open positions whose last price moved since [`Self::take_priced`].
    priced: HashSet<PositionKey>,
}

pub(super) fn new_order_id() -> BrokerOrderId {
    BrokerOrderId(format!("paper-{}", uuid::Uuid::new_v4().simple()))
}

fn rejected<T>(why: impl Into<String>) -> BrokerResult<T> {
    Err(BrokerError::Rejected(why.into()))
}

/// Whether a trade at `ltp` is better than `limit` for the order's side.
fn trades_through(side: Side, limit: Decimal, ltp: Decimal) -> bool {
    match side {
        Side::Buy => ltp < limit,
        Side::Sell => ltp > limit,
    }
}

fn reaches_trigger(side: Side, trigger: Decimal, ltp: Decimal) -> bool {
    match side {
        Side::Buy => ltp >= trigger,
        Side::Sell => ltp <= trigger,
    }
}

impl Book {
    /// `orders` oldest first, as saved. They carry on from `now`: what traded
    /// while the engine was off fills none of them.
    pub fn new(
        hours: PaperHours,
        orders: Vec<PaperOrder>,
        positions: Vec<PaperPosition>,
        now: DateTime<Utc>,
    ) -> Self {
        let key = |p: &PaperPosition| (p.position.instrument.clone(), p.position.product);
        Self {
            hours,
            orders: orders
                .into_iter()
                .map(|row| Entry {
                    row,
                    after: 0,
                    since: now,
                })
                .collect(),
            positions: positions.into_iter().map(|p| (key(&p), p)).collect(),
            priced: HashSet::new(),
        }
    }

    /// Puts a new order on the book. `after` is the number of the last tick
    /// published.
    pub fn place(
        &mut self,
        id: BrokerOrderId,
        tag: Option<OrderTag>,
        req: &OrderRequest,
        now: DateTime<Utc>,
        after: u64,
    ) -> BrokerResult<Changed> {
        self.check(req, None, now)?;
        self.add(id.clone(), tag, req.clone(), now, after);
        Ok(Changed {
            orders: vec![id],
            positions: vec![],
        })
    }

    fn add(
        &mut self,
        id: BrokerOrderId,
        tag: Option<OrderTag>,
        request: OrderRequest,
        now: DateTime<Utc>,
        after: u64,
    ) {
        self.orders.push(Entry {
            row: PaperOrder {
                order: BrokerOrder {
                    broker_order_id: id,
                    tag,
                    request,
                    status: OrderStatus::Open,
                    filled_quantity: 0,
                    average_price: None,
                    reason: None,
                    updated_at: None,
                },
                triggered: false,
                placed: now,
                changed: now,
            },
            after,
            since: now,
        });
    }

    /// Changes an open order's price, trigger price or quantity.
    pub fn modify(
        &mut self,
        id: &BrokerOrderId,
        updated: &OrderRequest,
        now: DateTime<Utc>,
        after: u64,
    ) -> BrokerResult<Changed> {
        let at = self.changeable(id)?;
        let row = &self.orders[at].row;
        let current = &row.order.request;
        let (priced, stops) = match current.order_type {
            OrderType::Market => (false, false),
            OrderType::Limit => (true, false),
            OrderType::StopLoss => (true, true),
            OrderType::StopLossMarket => (false, true),
        };
        if updated.price != current.price && !priced {
            return rejected("this order type has no price to change");
        }
        if updated.trigger_price != current.trigger_price {
            if !stops {
                return rejected("this order type has no trigger price to change");
            }
            if row.triggered {
                return rejected("the order has already triggered");
            }
        }
        let request = OrderRequest {
            price: updated.price,
            trigger_price: updated.trigger_price,
            quantity: updated.quantity,
            ..current.clone()
        };
        self.check(&request, Some(id), now)?;
        let entry = &mut self.orders[at];
        entry.row.order.request = request;
        entry.row.changed = now;
        entry.after = after;
        entry.since = now;
        Ok(Changed {
            orders: vec![id.clone()],
            positions: vec![],
        })
    }

    pub fn cancel(&mut self, id: &BrokerOrderId, now: DateTime<Utc>) -> BrokerResult<Changed> {
        let at = self.changeable(id)?;
        self.orders[at].cancel(None, now);
        Ok(Changed {
            orders: vec![id.clone()],
            positions: vec![],
        })
    }

    /// Triggers and fills what `tick`, the bus's tick `number`, reaches.
    pub fn on_tick(&mut self, number: u64, tick: &Tick) -> Changed {
        let mut changed = Changed::default();
        let key = &tick.instrument;
        // Pre-open prints and what comes after the close are not trades an
        // order could have been part of.
        let Some(DayTimes { open, close, .. }) = self.hours.day(key, ist_date(tick.time)) else {
            return changed;
        };
        if tick.time < open || tick.time >= close {
            return changed;
        }
        for at in 0..self.orders.len() {
            let entry = &mut self.orders[at];
            if !entry.is_open()
                || entry.req().instrument != *key
                || number <= entry.after
                || tick.time < entry.since - FRESH_FOR
            {
                continue;
            }
            let req = &entry.row.order.request;
            let limit = req.price.filter(|p| trades_through(req.side, *p, tick.ltp));
            let trigger = req.trigger_price;
            let price = match req.order_type {
                OrderType::Market => Some(tick.ltp),
                OrderType::Limit => limit,
                OrderType::StopLoss if entry.row.triggered => limit,
                OrderType::StopLossMarket if entry.row.triggered => Some(tick.ltp),
                OrderType::StopLoss | OrderType::StopLossMarket => {
                    if trigger.is_some_and(|t| reaches_trigger(req.side, t, tick.ltp)) {
                        entry.row.triggered = true;
                        entry.row.changed = tick.time;
                        // It fills from the next tick on.
                        entry.after = number;
                        changed.orders.push(entry.row.order.broker_order_id.clone());
                    }
                    None
                }
            };
            if let Some(price) = price {
                self.fill(at, price, tick.time, &mut changed);
            }
        }
        for (held, position) in &mut self.positions {
            if held.0 == *key && position.position.last_price != Some(tick.ltp) {
                position.position.last_price = Some(tick.ltp);
                if position.position.net_quantity != 0 {
                    self.priced.insert(held.clone());
                }
            }
        }
        changed
    }

    /// Does everything due by `now`: MIS square-off, the close of each
    /// session, and expiry. Doing it again changes nothing. `after` is the
    /// last tick that no longer counts for a closing order.
    pub fn advance(&mut self, now: DateTime<Utc>, after: u64) -> Changed {
        let mut changed = Changed::default();
        self.square_off(now, after, &mut changed);
        self.close_sessions(now, &mut changed);
        self.settle_expired(now, &mut changed);
        // Earlier days' orders stay in the store. The caller still has to
        // save the ones that ended just now.
        let today = paper_day(now);
        self.orders.retain(|e| {
            e.is_open()
                || paper_day(e.row.placed) >= today
                || changed.orders.contains(&e.row.order.broker_order_id)
        });
        changed
    }

    fn square_off(&mut self, now: DateTime<Utc>, after: u64, changed: &mut Changed) {
        for e in &mut self.orders {
            if !e.is_open() || e.is_own() || e.req().product != Product::Mis {
                continue;
            }
            let times = self.hours.day(&e.req().instrument, ist_date(e.row.placed));
            if let Some(t) = times.filter(|t| t.square_off <= now) {
                e.cancel(Some("MIS square-off"), t.square_off);
                changed.orders.push(e.row.order.broker_order_id.clone());
            }
        }
        let due: Vec<_> = self
            .positions
            .values()
            .filter(|p| p.position.product == Product::Mis && p.position.net_quantity != 0)
            .filter(|p| {
                let times = self.hours.day(&p.position.instrument, p.traded);
                times.is_some_and(|t| t.square_off <= now)
            })
            .filter(|p| !self.is_closing(&p.position))
            .map(|p| closing(&p.position, SQUARE_OFF))
            .collect();
        for request in due {
            let id = new_order_id();
            self.add(id.clone(), None, request, now, after);
            changed.orders.push(id);
        }
    }

    /// Whether an order of Prism's own is waiting to close `position`.
    fn is_closing(&self, position: &Position) -> bool {
        self.orders.iter().any(|e| {
            e.is_open()
                && e.is_own()
                && e.req().instrument == position.instrument
                && e.req().product == position.product
        })
    }

    /// Ends what is still open once its session is over: a closing order
    /// fills at the last price seen, any other is cancelled.
    fn close_sessions(&mut self, now: DateTime<Utc>, changed: &mut Changed) {
        for at in 0..self.orders.len() {
            let entry = &self.orders[at];
            if !entry.is_open() {
                continue;
            }
            let req = entry.req();
            let held = self.positions.get(&(req.instrument.clone(), req.product));
            let held = held.filter(|_| entry.is_own());
            // A closing order made late belongs to its position's day.
            let date = held.map_or(ist_date(entry.row.placed), |p| p.traded);
            let close = match self.hours.day(&req.instrument, date) {
                Some(t) if now < t.close + GRACE => continue,
                Some(t) => t.close,
                None => entry.row.placed,
            };
            if let Some(p) = held {
                let price = p.position.last_price.unwrap_or(p.position.average_price);
                self.fill_late(at, price, close, now, changed);
            } else {
                let entry = &mut self.orders[at];
                entry.cancel(Some("session closed"), close);
                changed.orders.push(entry.row.order.broker_order_id.clone());
            }
        }
    }

    /// Closes every position whose contract has stopped trading for good.
    /// Its open orders ended with the session.
    fn settle_expired(&mut self, now: DateTime<Utc>, changed: &mut Changed) {
        let due: Vec<_> = self
            .positions
            .values()
            .filter(|p| p.position.net_quantity != 0)
            .filter_map(|p| {
                let expired = self.hours.expires(&p.position.instrument)?;
                (expired + GRACE <= now).then(|| {
                    let price = p.position.last_price.unwrap_or_else(|| unseen(&p.position));
                    (closing(&p.position, SETTLEMENT), price, expired)
                })
            })
            .collect();
        for (request, price, expired) in due {
            self.add(new_order_id(), None, request, now, 0);
            self.fill_late(self.orders.len() - 1, price, expired, now, changed);
        }
    }

    /// Fills a closing order without a tick, for the day it was `due`. One
    /// from an earlier day shows in today's book, and says so.
    fn fill_late(
        &mut self,
        at: usize,
        price: Decimal,
        due: DateTime<Utc>,
        now: DateTime<Utc>,
        changed: &mut Changed,
    ) {
        if paper_day(due) < paper_day(now) {
            let row = &mut self.orders[at].row;
            let day = ist_date(due).format("%-d %b %Y");
            row.placed = now;
            row.order.reason = Some(format!("due {day}, while Prism was off"));
        }
        self.fill(at, price, due, changed);
    }

    /// Completes the order at `at` and moves its position.
    fn fill(&mut self, at: usize, price: Decimal, time: DateTime<Utc>, changed: &mut Changed) {
        let row = &mut self.orders[at].row;
        row.order.status = OrderStatus::Complete;
        row.order.filled_quantity = row.order.request.quantity;
        row.order.average_price = Some(price);
        row.changed = time;
        let id = &row.order.broker_order_id;
        if !changed.orders.contains(id) {
            changed.orders.push(id.clone());
        }

        let req = &row.order.request;
        let signed = match req.side {
            Side::Buy => i64::from(req.quantity),
            Side::Sell => -i64::from(req.quantity),
        };
        let key = (req.instrument.clone(), req.product);
        let day = ist_date(time);
        let held = self
            .positions
            .entry(key.clone())
            .or_insert_with(|| PaperPosition {
                position: Position {
                    instrument: req.instrument.clone(),
                    product: req.product,
                    net_quantity: 0,
                    average_price: Decimal::ZERO,
                    last_price: None,
                    realized_pnl: Decimal::ZERO,
                },
                traded: day,
            });
        if held.traded != day {
            held.position.realized_pnl = Decimal::ZERO;
            held.traded = day;
        }
        apply_fill(&mut held.position, signed, price);
        if !changed.positions.contains(&key) {
            changed.positions.push(key);
        }
    }

    /// Whether an order may stand as `req`: a new one, or `changing` after a
    /// modify.
    fn check(
        &self,
        req: &OrderRequest,
        changing: Option<&BrokerOrderId>,
        now: DateTime<Utc>,
    ) -> BrokerResult<()> {
        req.validate().map_err(BrokerError::Rejected)?;
        if req.validity == Validity::Ioc {
            return rejected("paper takes DAY orders only");
        }
        match (req.instrument.exchange, req.product) {
            (Exchange::Nse | Exchange::Bse, Product::Nrml) => {
                return rejected("NRML is for F&O: use CNC or MIS for shares");
            }
            (Exchange::Nse | Exchange::Bse, _) | (_, Product::Mis | Product::Nrml) => {}
            (_, Product::Cnc) => {
                return rejected("CNC is for shares: use NRML or MIS for F&O");
            }
        }
        if !self.hours.takes_orders(&req.instrument, now) {
            return Err(BrokerError::MarketClosed(req.instrument.clone()));
        }
        let times = self.hours.day(&req.instrument, ist_date(now));
        if req.product == Product::Mis
            && times.is_some_and(|t| t.square_off <= now)
            && i64::from(req.quantity) > self.left_to_close(req, changing)
        {
            return rejected(
                "MIS positions are being squared off: until the close, an MIS order can only reduce one",
            );
        }
        if req.product == Product::Cnc && req.side == Side::Sell {
            let left = self.left_to_close(req, changing);
            if i64::from(req.quantity) > left {
                return rejected(format!(
                    "a CNC sell needs shares you hold: {left} of {} are free to sell",
                    req.instrument
                ));
            }
        }
        Ok(())
    }

    /// How much of its position an order on `req`'s side can still close,
    /// less what open orders on that side already would.
    fn left_to_close(&self, req: &OrderRequest, except: Option<&BrokerOrderId>) -> i64 {
        let held = self.positions.get(&(req.instrument.clone(), req.product));
        let net = held.map_or(0, |p| p.position.net_quantity);
        let closable = match req.side {
            Side::Buy => -net,
            Side::Sell => net,
        };
        let waiting: i64 = self
            .orders
            .iter()
            .filter(|e| e.is_open() && Some(&e.row.order.broker_order_id) != except)
            .map(Entry::req)
            .filter(|o| {
                o.instrument == req.instrument && o.product == req.product && o.side == req.side
            })
            .map(|o| i64::from(o.quantity))
            .sum();
        (closable - waiting).max(0)
    }

    fn find(&self, id: &BrokerOrderId) -> Option<usize> {
        self.orders
            .iter()
            .position(|e| e.row.order.broker_order_id == *id)
    }

    /// Where an order you may modify or cancel is.
    fn changeable(&self, id: &BrokerOrderId) -> BrokerResult<usize> {
        let Some(at) = self.find(id) else {
            return rejected(format!("no order {id}"));
        };
        let status = self.orders[at].row.order.status;
        if status.is_final() {
            return rejected(format!("order is {status:?}, not open"));
        }
        if self.orders[at].is_own() {
            return rejected("Prism placed this order to close the position; it cannot be changed");
        }
        Ok(at)
    }

    pub fn by_tag(&self, tag: &OrderTag) -> Option<&BrokerOrderId> {
        let mut orders = self.orders.iter().map(|e| &e.row.order);
        orders
            .find(|o| o.tag == Some(*tag))
            .map(|o| &o.broker_order_id)
    }

    pub fn order(&self, id: &BrokerOrderId) -> Option<&PaperOrder> {
        self.find(id).map(|at| &self.orders[at].row)
    }

    /// The open positions whose last price is newer than when last asked.
    pub fn take_priced(&mut self) -> Vec<PositionKey> {
        self.priced.drain().collect()
    }

    pub fn position(&self, key: &PositionKey) -> Option<&PaperPosition> {
        self.positions.get(key)
    }

    /// The orders placed on paper day `today`, oldest first.
    pub fn orders(&self, today: NaiveDate) -> Vec<BrokerOrder> {
        self.orders
            .iter()
            .filter(|e| paper_day(e.row.placed) == today)
            .map(|e| BrokerOrder {
                updated_at: Some(e.row.changed),
                ..e.row.order.clone()
            })
            .collect()
    }

    /// Open positions, and flat ones traded on `today`. P&L realised on an
    /// earlier day is not today's.
    pub fn positions(&self, today: NaiveDate) -> Vec<Position> {
        let mut out: Vec<_> = self
            .positions
            .values()
            .filter(|p| p.position.net_quantity != 0 || p.traded == today)
            .map(|p| {
                let mut position = p.position.clone();
                if p.traded != today {
                    position.realized_pnl = Decimal::ZERO;
                }
                position
            })
            .collect();
        out.sort_by(|a, b| a.instrument.symbol.cmp(&b.instrument.symbol));
        out
    }
}

/// The order that closes all of `position`.
fn closing(position: &Position, strategy: &str) -> OrderRequest {
    let net = position.net_quantity;
    OrderRequest {
        instrument: position.instrument.clone(),
        side: if net > 0 { Side::Sell } else { Side::Buy },
        quantity: u32::try_from(net.unsigned_abs()).unwrap_or(u32::MAX),
        order_type: OrderType::Market,
        product: position.product,
        price: None,
        trigger_price: None,
        validity: Validity::Day,
        strategy: Some(strategy.into()),
    }
}

/// What an expired contract settles at when no price was ever seen: an
/// option is taken as worthless, a future as unchanged.
fn unseen(position: &Position) -> Decimal {
    let symbol = &position.instrument.symbol;
    if symbol.ends_with("CE") || symbol.ends_with("PE") {
        Decimal::ZERO
    } else {
        position.average_price
    }
}

/// Weighted-average position accounting. Closing quantity books realized
/// P&L against the average price; a flip opens the remainder at the fill.
pub(super) fn apply_fill(pos: &mut Position, qty: i64, price: Decimal) {
    let old = pos.net_quantity;
    let new = old + qty;
    if old == 0 || old.signum() == qty.signum() {
        let total = pos.average_price * Decimal::from(old.abs()) + price * Decimal::from(qty.abs());
        pos.average_price = total / Decimal::from(new.abs());
    } else {
        let closed = qty.abs().min(old.abs());
        let per_unit = (price - pos.average_price) * Decimal::from(old.signum());
        pos.realized_pnl += per_unit * Decimal::from(closed);
        if new == 0 {
            pos.average_price = Decimal::ZERO;
        } else if new.signum() != old.signum() {
            pos.average_price = price;
        }
    }
    pos.net_quantity = new;
}

#[cfg(test)]
mod tests {
    use super::super::hours::tests::{day, dec as at, evening, hours, infy, nfo};
    use super::*;
    use rust_decimal_macros::dec;

    /// 24 December 2026, a normal Thursday.
    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        at(24, h, m, s)
    }

    fn tick(ltp: Decimal, time: DateTime<Utc>) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume: None,
            time,
            previous_close: None,
        }
    }

    fn req(side: Side, order_type: OrderType, price: Decimal, trigger: Decimal) -> OrderRequest {
        let given = |p: Decimal| (!p.is_zero()).then_some(p);
        OrderRequest {
            instrument: infy(),
            side,
            quantity: 10,
            order_type,
            product: Product::Mis,
            price: given(price),
            trigger_price: given(trigger),
            validity: Validity::Day,
            strategy: None,
        }
    }

    fn market(side: Side, quantity: u32, product: Product) -> OrderRequest {
        OrderRequest {
            quantity,
            product,
            ..req(side, OrderType::Market, dec!(0), dec!(0))
        }
    }

    fn limit(side: Side, price: Decimal) -> OrderRequest {
        req(side, OrderType::Limit, price, dec!(0))
    }

    /// A book fed numbered ticks, as the broker feeds it.
    struct Desk {
        book: Book,
        number: u64,
        orders: usize,
    }

    impl Desk {
        fn new() -> Self {
            Self {
                book: Book::new(hours(), vec![], vec![], t(9, 0, 0)),
                number: 0,
                orders: 0,
            }
        }

        fn try_place(
            &mut self,
            r: &OrderRequest,
            now: DateTime<Utc>,
        ) -> BrokerResult<BrokerOrderId> {
            self.orders += 1;
            let id = BrokerOrderId(format!("paper-{}", self.orders));
            self.book
                .place(id.clone(), Some(OrderTag::new()), r, now, self.number)?;
            Ok(id)
        }

        fn place(&mut self, r: &OrderRequest, now: DateTime<Utc>) -> BrokerOrderId {
            self.try_place(r, now).unwrap()
        }

        fn tick(&mut self, ltp: Decimal, time: DateTime<Utc>) -> Changed {
            self.number += 1;
            self.book.on_tick(self.number, &tick(ltp, time))
        }

        fn status(&self, id: &BrokerOrderId) -> OrderStatus {
            self.book.order(id).unwrap().order.status
        }

        /// The fill price, or `None` while the order is open.
        fn filled(&self, id: &BrokerOrderId) -> Option<Decimal> {
            let order = &self.book.order(id).unwrap().order;
            let done = order.status == OrderStatus::Complete;
            assert_eq!(done, order.filled_quantity == order.request.quantity);
            assert_eq!(done, order.average_price.is_some());
            order.average_price
        }

        fn net(&self, product: Product) -> i64 {
            let position = self.book.position(&(infy(), product));
            position.map_or(0, |p| p.position.net_quantity)
        }
    }

    fn rejected<T: std::fmt::Debug>(r: BrokerResult<T>) -> bool {
        matches!(r, Err(BrokerError::Rejected(_)))
    }

    #[test]
    fn orders_say_when_they_last_changed() {
        let mut d = Desk::new();
        d.place(&limit(Side::Buy, dec!(100)), t(10, 0, 0));
        let updated_at = |d: &Desk| d.book.orders(day(24))[0].updated_at;
        assert_eq!(updated_at(&d), Some(t(10, 0, 0)));
        d.tick(dec!(99), t(10, 1, 0));
        assert_eq!(updated_at(&d), Some(t(10, 1, 0)), "when it filled");
    }

    #[test]
    fn a_limit_fills_only_when_price_trades_through_it() {
        for (side, through) in [(Side::Buy, dec!(99.95)), (Side::Sell, dec!(100.05))] {
            let mut d = Desk::new();
            let id = d.place(&limit(side, dec!(100)), t(10, 0, 0));
            assert_eq!(d.tick(dec!(100), t(10, 0, 1)), Changed::default());
            assert_eq!(d.filled(&id), None);
            let changed = d.tick(through, t(10, 0, 2));
            assert_eq!(d.filled(&id), Some(dec!(100)));
            assert_eq!(changed.orders, [id]);
            assert_eq!(changed.positions, [(infy(), Product::Mis)]);
        }
    }

    #[test]
    fn a_market_order_fills_at_the_next_tick() {
        let mut d = Desk::new();
        d.number = 7;
        let id = d.place(&market(Side::Buy, 10, Product::Mis), t(10, 0, 0));
        // Published before the order, and read after it.
        d.book.on_tick(7, &tick(dec!(99), t(10, 0, 0)));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(101), t(10, 0, 1));
        assert_eq!(d.filled(&id), Some(dec!(101)));
        assert_eq!(d.net(Product::Mis), 10);
    }

    #[test]
    fn sl_triggers_then_rests_as_a_limit() {
        let sl = |price| req(Side::Buy, OrderType::StopLoss, price, dec!(100));
        let mut d = Desk::new();
        let id = d.place(&sl(dec!(101)), t(10, 0, 0));
        // At the trigger, and already below the limit: it only triggers.
        assert_eq!(
            d.tick(dec!(100), t(10, 0, 1)).orders,
            std::slice::from_ref(&id)
        );
        assert!(d.book.order(&id).unwrap().triggered);
        d.tick(dec!(101), t(10, 0, 2));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(100.5), t(10, 0, 3));
        assert_eq!(d.filled(&id), Some(dec!(101)));

        // Trigger and limit alike.
        let mut d = Desk::new();
        let id = d.place(&sl(dec!(100)), t(10, 0, 0));
        d.tick(dec!(100), t(10, 0, 1));
        d.tick(dec!(100), t(10, 0, 2));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(99.9), t(10, 0, 3));
        assert_eq!(d.filled(&id), Some(dec!(100)));
    }

    #[test]
    fn slm_fills_at_the_tick_after_its_trigger() {
        let mut d = Desk::new();
        let slm = req(Side::Sell, OrderType::StopLossMarket, dec!(0), dec!(100));
        let id = d.place(&slm, t(10, 0, 0));
        d.tick(dec!(100.05), t(10, 0, 1));
        assert!(!d.book.order(&id).unwrap().triggered);
        // A gap through the trigger.
        d.tick(dec!(95), t(10, 0, 2));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(96), t(10, 0, 3));
        assert_eq!(d.filled(&id), Some(dec!(96)));
    }

    #[test]
    fn an_untriggered_stop_never_fills() {
        let mut d = Desk::new();
        let sl = req(Side::Buy, OrderType::StopLoss, dec!(106), dec!(105));
        let id = d.place(&sl, t(10, 0, 0));
        d.tick(dec!(99), t(10, 0, 1));
        assert_eq!(d.status(&id), OrderStatus::Open);
        assert!(!d.book.order(&id).unwrap().triggered);
    }

    #[test]
    fn the_position_book_carries_the_last_price() {
        let mis = holding(infy(), Product::Mis, 10, None, day(24));
        let mut d = Desk::with(hours(), vec![mis]);
        assert_eq!(d.book.positions(day(24))[0].last_price, None);
        d.tick(dec!(101), t(10, 0, 0));
        assert_eq!(d.book.positions(day(24))[0].last_price, Some(dec!(101)));
    }

    #[test]
    fn ticks_outside_the_session_fill_nothing() {
        let mut d = Desk::new();
        let id = d.place(&market(Side::Buy, 10, Product::Mis), t(9, 5, 0));
        d.tick(dec!(90), t(9, 7, 0));
        d.tick(dec!(110), t(15, 30, 1));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(100), t(9, 15, 0));
        assert_eq!(d.filled(&id), Some(dec!(100)));
        let last = |d: &Desk| {
            d.book
                .position(&(infy(), Product::Mis))
                .unwrap()
                .position
                .last_price
        };
        d.tick(dec!(110), t(15, 30, 0));
        assert_eq!(last(&d), Some(dec!(100)));
        d.tick(dec!(108), t(15, 29, 59));
        assert_eq!(last(&d), Some(dec!(108)));
    }

    #[test]
    fn an_old_trade_repeated_fills_nothing() {
        let mut d = Desk::new();
        let id = d.place(&market(Side::Buy, 10, Product::Mis), t(11, 0, 0));
        d.tick(dec!(90), t(10, 58, 59));
        assert_eq!(d.filled(&id), None);
        // Within what two clocks may differ by, which is 60 s.
        d.tick(dec!(100), t(10, 59, 0));
        assert_eq!(d.filled(&id), Some(dec!(100)));
    }

    #[test]
    fn a_modify_keeps_the_id_and_waits_for_a_later_tick() {
        let mut d = Desk::new();
        let id = d.place(&limit(Side::Buy, dec!(100)), t(10, 0, 0));
        d.number = 5;
        let raised = limit(Side::Buy, dec!(102));
        let changed = d.book.modify(&id, &raised, t(10, 1, 0), 5).unwrap();
        assert_eq!(changed.orders, std::slice::from_ref(&id));
        d.book.on_tick(5, &tick(dec!(101), t(10, 1, 0)));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(101), t(10, 1, 1));
        assert_eq!(d.filled(&id), Some(dec!(102)));
        assert_eq!(d.book.orders(day(24)).len(), 1);
    }

    #[test]
    fn a_modify_sets_only_what_the_order_has() {
        let mut d = Desk::new();
        let modify = |d: &mut Desk, id: &BrokerOrderId, r: &OrderRequest| {
            let number = d.number;
            d.book.modify(id, r, t(10, 1, 0), number)
        };
        let slm = req(Side::Buy, OrderType::StopLossMarket, dec!(0), dec!(105));
        let id = d.place(&slm, t(10, 0, 0));
        let mut priced = slm.clone();
        priced.price = Some(dec!(1));
        assert!(rejected(modify(&mut d, &id, &priced)));

        let id = d.place(&limit(Side::Buy, dec!(90)), t(10, 0, 0));
        let mut triggered = limit(Side::Buy, dec!(90));
        triggered.trigger_price = Some(dec!(1));
        assert!(rejected(modify(&mut d, &id, &triggered)));

        let sl = |price, trigger| req(Side::Buy, OrderType::StopLoss, price, trigger);
        let id = d.place(&sl(dec!(101), dec!(100)), t(10, 0, 0));
        modify(&mut d, &id, &sl(dec!(101.5), dec!(99))).unwrap();
        d.tick(dec!(102), t(10, 2, 0));
        assert!(rejected(modify(&mut d, &id, &sl(dec!(101.5), dec!(98)))));
        modify(&mut d, &id, &sl(dec!(103), dec!(99))).unwrap();
        d.tick(dec!(102), t(10, 2, 1));
        assert_eq!(d.filled(&id), Some(dec!(103)));
        // Nothing that cannot be ordered can be modified to.
        let id = d.place(&limit(Side::Buy, dec!(90)), t(10, 0, 0));
        let mut none = limit(Side::Buy, dec!(90));
        none.quantity = 0;
        assert!(rejected(modify(&mut d, &id, &none)));
    }

    #[test]
    fn a_finished_order_cannot_change() {
        let mut d = Desk::new();
        let done = d.place(&limit(Side::Buy, dec!(100)), t(10, 0, 0));
        d.tick(dec!(99), t(10, 0, 1));
        let gone = d.place(&limit(Side::Buy, dec!(100)), t(10, 0, 2));
        d.book.cancel(&gone, t(10, 0, 3)).unwrap();
        d.tick(dec!(99), t(10, 0, 4));
        assert_eq!(d.status(&gone), OrderStatus::Cancelled);
        assert_eq!(d.net(Product::Mis), 10);
        for id in [done, gone, BrokerOrderId("paper-9".into())] {
            let change = limit(Side::Buy, dec!(101));
            assert!(rejected(d.book.modify(&id, &change, t(10, 1, 0), 9)));
            assert!(rejected(d.book.cancel(&id, t(10, 1, 0))));
        }
    }

    #[test]
    fn a_closed_market_takes_no_orders() {
        let mut d = Desk::new();
        for r in [
            market(Side::Buy, 1, Product::Mis),
            limit(Side::Buy, dec!(100)),
            req(Side::Buy, OrderType::StopLoss, dec!(101), dec!(100)),
            req(Side::Buy, OrderType::StopLossMarket, dec!(0), dec!(100)),
        ] {
            let refused = d.try_place(&r, t(15, 30, 0));
            assert!(matches!(refused, Err(BrokerError::MarketClosed(k)) if k == infy()));
        }
        let mut ioc = limit(Side::Buy, dec!(100));
        ioc.validity = Validity::Ioc;
        assert!(rejected(d.try_place(&ioc, t(10, 0, 0))));
        let mut unpriced = limit(Side::Buy, dec!(100));
        unpriced.price = None;
        assert!(rejected(d.try_place(&unpriced, t(10, 0, 0))));
        assert!(d.book.orders(day(24)).is_empty());
    }

    #[test]
    fn cnc_sells_need_the_shares() {
        let mut d = Desk::new();
        let sell = |quantity| OrderRequest {
            quantity,
            product: Product::Cnc,
            ..limit(Side::Sell, dec!(200))
        };
        assert!(rejected(d.try_place(&sell(1), t(10, 0, 0))));
        d.place(&market(Side::Buy, 10, Product::Cnc), t(10, 0, 0));
        d.tick(dec!(100), t(10, 0, 1));
        assert!(rejected(d.try_place(&sell(11), t(10, 0, 2))));
        let six = d.place(&sell(6), t(10, 0, 2));
        assert!(rejected(d.try_place(&sell(5), t(10, 0, 2))));
        d.place(&sell(4), t(10, 0, 2));
        let n = d.number;
        assert!(rejected(d.book.modify(&six, &sell(7), t(10, 0, 3), n)));
        d.book.modify(&six, &sell(5), t(10, 0, 3), n).unwrap();
        // Intraday, anything may be sold short.
        d.place(&limit(Side::Sell, dec!(200)), t(10, 0, 2));
    }

    #[test]
    fn each_segment_takes_its_own_products() {
        let mut d = Desk::new();
        for (key, product, ok) in [
            (infy(), Product::Mis, true),
            (infy(), Product::Cnc, true),
            (infy(), Product::Nrml, false),
            (nfo(NEAR), Product::Mis, true),
            (nfo(NEAR), Product::Nrml, true),
            (nfo(NEAR), Product::Cnc, false),
        ] {
            let mut buy = market(Side::Buy, 75, product);
            buy.instrument = key.clone();
            let placed = d.try_place(&buy, t(10, 0, 0));
            assert_eq!(rejected(placed), !ok, "{key} {product:?}");
        }
    }

    #[test]
    fn an_old_trade_repeated_after_a_modify_fills_nothing() {
        let mut d = Desk::new();
        let id = d.place(&limit(Side::Buy, dec!(100)), t(10, 0, 0));
        d.tick(dec!(101), t(10, 5, 0));
        let (raised, n) = (limit(Side::Buy, dec!(102)), d.number);
        d.book.modify(&id, &raised, t(11, 0, 0), n).unwrap();
        // The feed reconnects, and says again what it last said.
        d.tick(dec!(101), t(10, 5, 0));
        assert_eq!(d.filled(&id), None);
        d.tick(dec!(101), t(11, 0, 1));
        assert_eq!(d.filled(&id), Some(dec!(102)));
    }

    #[test]
    fn a_fill_can_flip_a_position() {
        let mut d = Desk::new();
        d.place(&market(Side::Buy, 5, Product::Mis), t(10, 0, 0));
        d.tick(dec!(200), t(10, 0, 1));
        d.place(&market(Side::Sell, 8, Product::Mis), t(10, 0, 2));
        d.tick(dec!(190), t(10, 0, 3));
        let flipped = &d.book.positions(day(24))[0];
        assert_eq!(flipped.net_quantity, -3);
        assert_eq!(flipped.average_price, dec!(190));
        assert_eq!(flipped.realized_pnl, dec!(-50));
    }

    fn held(symbol: &str, net: i64, average: Decimal, realized: Decimal) -> PaperPosition {
        PaperPosition {
            position: Position {
                instrument: nfo(symbol),
                product: Product::Nrml,
                net_quantity: net,
                average_price: average,
                last_price: None,
                realized_pnl: realized,
            },
            traded: day(23),
        }
    }

    #[test]
    fn yesterdays_realised_pnl_is_not_todays() {
        let rows = vec![
            held("NIFTY29DEC26FUT", 10, dec!(100), dec!(300)),
            held("BANKNIFTY29DEC26FUT", 0, dec!(0), dec!(300)),
        ];
        let mut d = Desk::new();
        d.book = Book::new(hours(), vec![], rows, t(9, 0, 0));
        assert_eq!(d.book.positions(day(23)).len(), 2);
        let today = d.book.positions(day(24));
        assert_eq!(today.len(), 1);
        assert_eq!(today[0].realized_pnl, dec!(0));

        let mut sell = market(Side::Sell, 10, Product::Nrml);
        sell.instrument = nfo("NIFTY29DEC26FUT");
        d.place(&sell, t(10, 0, 0));
        let mut at_105 = tick(dec!(105), t(10, 0, 1));
        at_105.instrument = sell.instrument;
        d.book.on_tick(1, &at_105);
        assert_eq!(d.book.positions(day(24))[0].realized_pnl, dec!(50));
    }

    fn flat() -> Position {
        held("TCS", 0, dec!(0), dec!(0)).position
    }

    #[test]
    fn average_then_close_for_profit() {
        let mut p = flat();
        apply_fill(&mut p, 10, dec!(100));
        apply_fill(&mut p, 10, dec!(110));
        assert_eq!(p.average_price, dec!(105));
        apply_fill(&mut p, -20, dec!(120));
        assert_eq!(p.net_quantity, 0);
        assert_eq!(p.realized_pnl, dec!(300));
    }

    #[test]
    fn flip_long_to_short() {
        let mut p = flat();
        apply_fill(&mut p, 5, dec!(200));
        apply_fill(&mut p, -8, dec!(190));
        assert_eq!(p.realized_pnl, dec!(-50));
        assert_eq!(p.net_quantity, -3);
        assert_eq!(p.average_price, dec!(190));
    }

    /// The ten sample trades of the P-18 plan, worked out by hand there.
    #[test]
    fn ten_sample_trades_match_a_hand_calculation() {
        use crate::pnl::{DayPnl, PositionRow};
        use Product::{Cnc, Mis, Nrml};
        use Side::{Buy, Sell};
        let (fut, call) = (nfo(NEAR), nfo("NIFTY29DEC2624000CE"));
        let mut d = Desk::new();
        let mut minute = 0;
        let mut trade =
            |d: &mut Desk, order: Option<(Side, u32, Product)>, key: &InstrumentKey, price| {
                minute += 1;
                if let Some((side, quantity, product)) = order {
                    let mut order = market(side, quantity, product);
                    order.instrument = key.clone();
                    d.place(&order, t(10, minute, 0));
                }
                d.number += 1;
                let mut at = tick(price, t(10, minute, 1));
                at.instrument = key.clone();
                d.book.on_tick(d.number, &at);
            };
        trade(&mut d, Some((Buy, 100, Cnc)), &infy(), dec!(1500));
        trade(&mut d, Some((Buy, 50, Cnc)), &infy(), dec!(1530));
        trade(&mut d, Some((Sell, 60, Cnc)), &infy(), dec!(1525));
        trade(&mut d, Some((Sell, 40, Mis)), &infy(), dec!(1520));
        trade(&mut d, Some((Buy, 100, Mis)), &infy(), dec!(1515));
        trade(&mut d, Some((Buy, 65, Nrml)), &fut, dec!(24000));
        trade(&mut d, Some((Sell, 130, Nrml)), &fut, dec!(24060));
        trade(&mut d, Some((Buy, 130, Nrml)), &call, dec!(100));
        trade(&mut d, Some((Sell, 65, Nrml)), &call, dec!(92.50));
        trade(&mut d, Some((Sell, 65, Nrml)), &call, dec!(110.25));
        trade(&mut d, None, &infy(), dec!(1520));
        trade(&mut d, None, &fut, dec!(24100));

        let rows = d.book.positions(day(24)).into_iter();
        let rows: Vec<_> = rows.map(|p| PositionRow::new("paper", p, None)).collect();
        let of = |key: &InstrumentKey, product| {
            let mut found = rows
                .iter()
                .filter(|r| r.position.instrument == *key && r.position.product == product);
            let r = found.next().unwrap();
            (
                r.position.net_quantity,
                r.position.average_price,
                r.position.realized_pnl,
                r.unrealized_pnl.unwrap(),
            )
        };
        assert_eq!(rows.len(), 4);
        assert_eq!(of(&infy(), Cnc), (90, dec!(1510), dec!(900), dec!(900)));
        assert_eq!(of(&infy(), Mis), (60, dec!(1515), dec!(200), dec!(300)));
        assert_eq!(of(&fut, Nrml), (-65, dec!(24060), dec!(3900), dec!(-2600)));
        assert_eq!(of(&call, Nrml), (0, dec!(0), dec!(178.75), dec!(0)));
        let expected = DayPnl {
            realized_pnl: dec!(5178.75),
            unrealized_pnl: dec!(-1400),
            pnl: dec!(3778.75),
            complete: true,
        };
        assert_eq!(DayPnl::of(&rows), expected);
    }

    const NEAR: &str = "NIFTY29DEC26FUT";
    const FAR: &str = "NIFTY26JAN27FUT";

    /// A position last traded on `traded`, at 100.
    fn holding(
        key: InstrumentKey,
        product: Product,
        net: i64,
        last: Option<Decimal>,
        traded: NaiveDate,
    ) -> PaperPosition {
        PaperPosition {
            position: Position {
                instrument: key,
                product,
                net_quantity: net,
                average_price: dec!(100),
                last_price: last,
                realized_pnl: dec!(0),
            },
            traded,
        }
    }

    impl Desk {
        fn with(hours: PaperHours, positions: Vec<PaperPosition>) -> Self {
            Self {
                book: Book::new(hours, vec![], positions, t(9, 0, 0)),
                ..Self::new()
            }
        }

        fn advance(&mut self, now: DateTime<Utc>) -> Changed {
            self.book.advance(now, self.number)
        }

        /// The orders Prism made itself, as shown on `today`.
        fn own(&self, today: NaiveDate) -> Vec<BrokerOrder> {
            let mut orders = self.book.orders(today);
            orders.retain(|o| o.tag.is_none());
            orders
        }
    }

    #[test]
    fn mis_is_squared_off_at_1515() {
        let mut d = Desk::new();
        d.place(&market(Side::Buy, 10, Product::Mis), t(10, 0, 0));
        d.tick(dec!(100), t(10, 0, 1));
        let mis = d.place(&limit(Side::Sell, dec!(120)), t(10, 0, 2));
        let mut keeps = limit(Side::Buy, dec!(80));
        keeps.product = Product::Cnc;
        let cnc = d.place(&keeps, t(10, 0, 2));

        assert_eq!(d.advance(t(15, 14, 59)), Changed::default());
        let changed = d.advance(t(15, 15, 0));
        assert_eq!(d.status(&mis), OrderStatus::Cancelled);
        let why = d.book.order(&mis).unwrap().order.reason.clone();
        assert_eq!(why.as_deref(), Some("MIS square-off"));
        assert_eq!(d.status(&cnc), OrderStatus::Open);
        let own = d.own(day(24));
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].status, OrderStatus::Open);
        let r = &own[0].request;
        assert_eq!((r.side, r.quantity), (Side::Sell, 10));
        assert_eq!(r.order_type, OrderType::Market);
        assert_eq!(r.strategy.as_deref(), Some(SQUARE_OFF));
        assert_eq!(changed.orders, [mis, own[0].broker_order_id.clone()]);
        assert_eq!(d.advance(t(15, 15, 1)), Changed::default());

        d.tick(dec!(105), t(15, 15, 2));
        assert_eq!(d.filled(&own[0].broker_order_id), Some(dec!(105)));
        assert_eq!(d.net(Product::Mis), 0);
        assert_eq!(d.book.positions(day(24))[0].realized_pnl, dec!(50));
        assert_eq!(d.advance(t(15, 16, 0)), Changed::default());
    }

    #[test]
    fn an_evening_session_squares_off_before_its_close() {
        let mis = holding(infy(), Product::Mis, 10, None, day(24));
        let mut d = Desk::with(evening(), vec![mis]);
        assert_eq!(d.advance(t(18, 59, 59)), Changed::default());
        d.advance(t(19, 0, 0));
        assert_eq!(d.own(day(24)).len(), 1);
    }

    #[test]
    fn without_a_tick_square_off_uses_the_last_price() {
        for (last, price) in [(Some(dec!(98)), dec!(98)), (None, dec!(100))] {
            let mis = holding(infy(), Product::Mis, -10, last, day(24));
            let mut d = Desk::with(hours(), vec![mis]);
            d.advance(t(15, 15, 0));
            d.advance(t(15, 30, 4));
            assert_eq!(d.own(day(24))[0].status, OrderStatus::Open);
            d.advance(t(15, 30, 5));
            let closed = &d.own(day(24))[0];
            assert_eq!(closed.average_price, Some(price));
            assert_eq!(closed.request.side, Side::Buy);
            assert_eq!(closed.reason, None);
            assert_eq!(d.net(Product::Mis), 0);
        }
    }

    #[test]
    fn after_square_off_mis_orders_may_only_reduce() {
        let mut d = Desk::new();
        let buy = market(Side::Buy, 1, Product::Mis);
        assert!(rejected(d.try_place(&buy, t(15, 20, 0))));
        d.place(&market(Side::Buy, 1, Product::Cnc), t(15, 20, 0));

        let mis = holding(infy(), Product::Mis, 10, None, day(24));
        let mut d = Desk::with(hours(), vec![mis]);
        // Due, and not yet begun: selling what is held is fine.
        assert!(rejected(d.try_place(&buy, t(15, 15, 0))));
        let more = market(Side::Sell, 11, Product::Mis);
        assert!(rejected(d.try_place(&more, t(15, 15, 0))));
        d.place(&market(Side::Sell, 4, Product::Mis), t(15, 15, 0));
        d.advance(t(15, 15, 1));
        // Prism is selling all 10 now, so another sale would go short.
        let by_hand = market(Side::Sell, 10, Product::Mis);
        assert!(rejected(d.try_place(&by_hand, t(15, 15, 2))));
        d.tick(dec!(101), t(15, 15, 3));
        assert_eq!(d.net(Product::Mis), 0);
    }

    #[test]
    fn prisms_own_orders_cannot_be_changed() {
        let mis = holding(infy(), Product::Mis, 10, None, day(24));
        let mut d = Desk::with(hours(), vec![mis]);
        let mut named = limit(Side::Buy, dec!(90));
        named.product = Product::Cnc;
        named.strategy = Some(SQUARE_OFF.into());
        let yours = d.place(&named, t(10, 0, 0));
        d.advance(t(15, 15, 0));
        let own = d.own(day(24)).remove(0);
        let id = own.broker_order_id;
        assert!(rejected(d.book.cancel(&id, t(15, 15, 1))));
        let modified = d.book.modify(&id, &own.request, t(15, 15, 1), 0);
        assert!(rejected(modified));
        d.book.cancel(&yours, t(15, 15, 1)).unwrap();
    }

    #[test]
    fn open_orders_end_with_the_session() {
        let mut d = Desk::new();
        let mut cash = limit(Side::Buy, dec!(90));
        cash.product = Product::Cnc;
        let mut fno = limit(Side::Buy, dec!(90));
        (fno.instrument, fno.product) = (nfo(FAR), Product::Nrml);
        let (cash, fno) = (d.place(&cash, t(10, 0, 0)), d.place(&fno, t(10, 0, 0)));
        assert_eq!(d.advance(t(15, 30, 4)), Changed::default());
        assert_eq!(d.advance(t(15, 30, 5)).orders, std::slice::from_ref(&cash));
        let ended = &d.book.order(&cash).unwrap().order;
        assert_eq!(ended.status, OrderStatus::Cancelled);
        assert_eq!(ended.reason.as_deref(), Some("session closed"));
        assert_eq!(d.advance(t(15, 45, 4)), Changed::default());
        d.advance(t(15, 45, 5));
        assert_eq!(d.status(&fno), OrderStatus::Cancelled);
    }

    fn nrml(symbol: &str, net: i64, last: Option<Decimal>) -> PaperPosition {
        holding(nfo(symbol), Product::Nrml, net, last, day(24))
    }

    #[test]
    fn an_expired_contract_settles_at_its_last_price() {
        let rows = vec![
            nrml(NEAR, 75, Some(dec!(24100))),
            nrml(FAR, 75, Some(dec!(24200))),
        ];
        let mut d = Desk::with(hours(), rows);
        assert_eq!(d.advance(at(29, 15, 30, 4)), Changed::default());
        let changed = d.advance(at(29, 15, 30, 5));
        assert_eq!(changed.positions, [(nfo(NEAR), Product::Nrml)]);
        let own = d.own(day(29));
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].status, OrderStatus::Complete);
        assert_eq!(own[0].average_price, Some(dec!(24100)));
        assert_eq!(own[0].request.strategy.as_deref(), Some(SETTLEMENT));
        assert_eq!(own[0].reason, None);
        let shown = d.book.positions(day(29));
        let (far, near) = (&shown[0], &shown[1]);
        assert_eq!((far.net_quantity, near.net_quantity), (75, 0));
        assert_eq!(near.realized_pnl, dec!(1800000));
    }

    #[test]
    fn the_last_tick_counts_before_settlement() {
        let mut d = Desk::with(hours(), vec![nrml(NEAR, 75, Some(dec!(100)))]);
        let mut buy = limit(Side::Buy, dec!(95));
        (buy.instrument, buy.product, buy.quantity) = (nfo(NEAR), Product::Nrml, 75);
        let id = d.place(&buy, at(29, 15, 0, 0));
        let mut last = tick(dec!(90), at(29, 15, 29, 59));
        last.instrument = nfo(NEAR);
        d.book.on_tick(1, &last);
        assert_eq!(d.filled(&id), Some(dec!(95)));
        d.advance(at(29, 15, 30, 5));
        let settled = &d.own(day(29))[0];
        assert_eq!(settled.filled_quantity, 150);
        assert_eq!(settled.average_price, Some(dec!(90)));
    }

    #[test]
    fn with_no_price_an_option_settles_at_zero() {
        for (symbol, price) in [
            ("NIFTY29DEC2624000CE", dec!(0)),
            ("NIFTY29DEC2624000PE", dec!(0)),
            (NEAR, dec!(100)),
        ] {
            let mut d = Desk::with(hours(), vec![nrml(symbol, 75, None)]);
            d.advance(at(29, 15, 30, 5));
            assert_eq!(d.own(day(29))[0].average_price, Some(price), "{symbol}");
        }
    }

    #[test]
    fn what_was_missed_is_done_at_the_next_start() {
        let mis = holding(infy(), Product::Mis, 10, Some(dec!(98)), day(24));
        let rows = vec![mis, nrml(NEAR, 75, Some(dec!(110)))];
        let mut d = Desk::with(hours(), rows);
        let mut resting = limit(Side::Buy, dec!(90));
        resting.product = Product::Cnc;
        let old = d.place(&resting, t(10, 0, 0));
        let changed = d.advance(at(30, 10, 0, 0));
        assert!(changed.orders.contains(&old));
        assert_eq!(d.status(&old), OrderStatus::Cancelled);

        assert!(d.book.positions(day(30)).is_empty());
        let own = d.own(day(30));
        let done: Vec<_> = own
            .iter()
            .map(|o| (o.average_price.unwrap(), o.reason.as_deref().unwrap()))
            .collect();
        assert_eq!(
            done,
            [
                (dec!(98), "due 24 Dec 2026, while Prism was off"),
                (dec!(110), "due 29 Dec 2026, while Prism was off"),
            ]
        );
        // The P&L is that day's.
        let closed = d.book.position(&(infy(), Product::Mis)).unwrap();
        assert_eq!(closed.traded, day(24));
        assert_eq!(closed.position.realized_pnl, dec!(-20));
        // Earlier days' orders are the store's from here on.
        d.advance(at(30, 10, 0, 1));
        assert!(d.book.order(&old).is_none());
        assert_eq!(d.own(day(30)).len(), 2);
    }

    #[test]
    fn a_square_off_left_waiting_overnight_ends_on_its_own_day() {
        let mis = holding(infy(), Product::Mis, 10, Some(dec!(98)), day(23));
        let mut d = Desk::with(hours(), vec![mis]);
        d.advance(at(23, 15, 15, 0));
        d.advance(t(9, 30, 0));
        let own = d.own(day(24));
        assert_eq!(own[0].average_price, Some(dec!(98)));
        assert_eq!(
            own[0].reason.as_deref(),
            Some("due 23 Dec 2026, while Prism was off")
        );
    }

    #[test]
    fn a_late_start_in_the_session_uses_the_next_tick() {
        let mis = holding(infy(), Product::Mis, 10, Some(dec!(98)), day(24));
        let mut d = Desk::with(hours(), vec![mis]);
        d.advance(t(15, 20, 0));
        assert_eq!(d.own(day(24))[0].status, OrderStatus::Open);
        d.tick(dec!(97), t(15, 20, 1));
        assert_eq!(d.own(day(24))[0].average_price, Some(dec!(97)));
    }

    #[test]
    fn cnc_and_nrml_carry_overnight() {
        let cnc = holding(infy(), Product::Cnc, 10, Some(dec!(98)), day(23));
        let mut d = Desk::with(hours(), vec![cnc, nrml(FAR, -75, None)]);
        assert_eq!(d.advance(t(15, 45, 5)), Changed::default());
        assert_eq!(d.advance(at(28, 9, 0, 0)), Changed::default());
        assert_eq!(d.book.positions(day(28)).len(), 2);
    }
}

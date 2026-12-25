//! The paper broker's own book: its orders and positions. They are saved
//! together, so a crash cannot leave a fill without its position.

use crate::{Store, StoreResult, code, date, decimal, from_ms, parse, to_ms};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use prism_core::{
    BrokerOrder, BrokerOrderId, InstrumentKey, OrderRequest, OrderTag, Position, Validity,
};
use rusqlite::{OptionalExtension, Row, params};
use rust_decimal::Decimal;

/// An order in the paper broker's book.
#[derive(Debug, Clone, PartialEq)]
pub struct PaperOrder {
    /// Its tag is `None` on orders Prism makes itself (square-off, expiry).
    /// Its `updated_at` is not set here: `changed` says it.
    pub order: BrokerOrder,
    /// An SL or SL-M whose trigger price has been reached.
    pub triggered: bool,
    /// Decides which day's order book shows it.
    pub placed: DateTime<Utc>,
    /// The last change; for a fill, the time its P&L belongs to.
    pub changed: DateTime<Utc>,
}

/// A position in the paper broker's book.
#[derive(Debug, Clone, PartialEq)]
pub struct PaperPosition {
    /// Its `realized_pnl` is that of the day it was last traded, its
    /// `last_price` the last seen in a session, to close at when no tick
    /// comes.
    pub position: Position,
    /// IST day of the last fill.
    pub traded: NaiveDate,
}

/// Where the paper broker keeps its book.
#[async_trait]
pub trait PaperStore: Send + Sync {
    /// Orders still open or placed at or after `since`, oldest first, and
    /// every position.
    async fn load_paper(
        &self,
        since: DateTime<Utc>,
    ) -> StoreResult<(Vec<PaperOrder>, Vec<PaperPosition>)>;

    /// Writes both in one transaction, replacing rows with the same key.
    async fn save_paper(
        &self,
        orders: Vec<PaperOrder>,
        positions: Vec<PaperPosition>,
    ) -> StoreResult<()>;

    /// The order carrying `tag`, however old.
    async fn paper_order_by_tag(&self, tag: &OrderTag) -> StoreResult<Option<BrokerOrderId>>;
}

fn text(d: Option<Decimal>) -> Option<String> {
    d.map(|d| d.to_string())
}

/// Reads a row's columns in the order the queries below name them. The
/// outer error is SQLite's, the inner one a value that cannot be read.
fn read_order(r: &Row<'_>) -> rusqlite::Result<StoreResult<PaperOrder>> {
    let (exchange, symbol): (String, String) = (r.get(2)?, r.get(3)?);
    let (side, order_type, product): (String, String, String) = (r.get(4)?, r.get(6)?, r.get(7)?);
    let (tag, status): (Option<String>, String) = (r.get(1)?, r.get(11)?);
    let prices: [Option<String>; 3] = [r.get(8)?, r.get(9)?, r.get(14)?];
    let (id, quantity, strategy) = (r.get(0)?, r.get(5)?, r.get(10)?);
    let (triggered, filled_quantity, reason) = (r.get(12)?, r.get(13)?, r.get(15)?);
    let (placed, changed) = (r.get(16)?, r.get(17)?);
    let price = |i: usize| prices[i].as_deref().map(decimal).transpose();
    let read = || {
        Ok(PaperOrder {
            order: BrokerOrder {
                broker_order_id: BrokerOrderId(id),
                tag: tag.map(parse).transpose()?,
                request: OrderRequest {
                    instrument: InstrumentKey::new(parse(exchange)?, symbol),
                    side: parse(side)?,
                    quantity,
                    order_type: parse(order_type)?,
                    product: parse(product)?,
                    price: price(0)?,
                    trigger_price: price(1)?,
                    validity: Validity::Day,
                    strategy,
                },
                status: parse(status)?,
                filled_quantity,
                average_price: price(2)?,
                reason,
                updated_at: None,
            },
            triggered,
            placed: from_ms(placed)?,
            changed: from_ms(changed)?,
        })
    };
    Ok(read())
}

fn read_position(r: &Row<'_>) -> rusqlite::Result<StoreResult<PaperPosition>> {
    let (exchange, symbol, product): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
    let net_quantity = r.get(3)?;
    let (average, realized): (String, String) = (r.get(4)?, r.get(5)?);
    let (last, traded): (Option<String>, String) = (r.get(6)?, r.get(7)?);
    let read = || {
        Ok(PaperPosition {
            position: Position {
                instrument: InstrumentKey::new(parse(exchange)?, symbol),
                product: parse(product)?,
                net_quantity,
                average_price: decimal(&average)?,
                last_price: last.as_deref().map(decimal).transpose()?,
                realized_pnl: decimal(&realized)?,
            },
            traded: date(&traded)?,
        })
    };
    Ok(read())
}

#[async_trait]
impl PaperStore for Store {
    async fn load_paper(
        &self,
        since: DateTime<Utc>,
    ) -> StoreResult<(Vec<PaperOrder>, Vec<PaperPosition>)> {
        self.run(move |c| {
            let mut q = c.prepare(
                "SELECT id, tag, exchange, symbol, side, quantity, order_type, product, price,
                        trigger_price, strategy, status, triggered, filled_quantity,
                        average_price, reason, placed, changed
                 FROM paper_orders WHERE placed >= ?1 OR status IN ('pending', 'open')
                 ORDER BY placed, rowid",
            )?;
            let orders = q
                .query_map([to_ms(since)], read_order)?
                .map(|r| r?)
                .collect::<StoreResult<_>>()?;
            let mut q = c.prepare(
                "SELECT exchange, symbol, product, net_quantity, average_price, realized_pnl,
                        last_price, traded
                 FROM paper_positions",
            )?;
            let positions = q
                .query_map([], read_position)?
                .map(|r| r?)
                .collect::<StoreResult<_>>()?;
            Ok((orders, positions))
        })
        .await
    }

    async fn save_paper(
        &self,
        orders: Vec<PaperOrder>,
        positions: Vec<PaperPosition>,
    ) -> StoreResult<()> {
        self.run(move |c| {
            let tx = c.transaction()?;
            {
                // An order keeps its tag, instrument, side, type and product.
                let mut save = tx.prepare_cached(
                    "INSERT INTO paper_orders (id, tag, exchange, symbol, side, quantity,
                        order_type, product, price, trigger_price, strategy, status, triggered,
                        filled_quantity, average_price, reason, placed, changed)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                        ?16, ?17, ?18)
                     ON CONFLICT (id) DO UPDATE SET
                        quantity = excluded.quantity, price = excluded.price,
                        trigger_price = excluded.trigger_price, status = excluded.status,
                        triggered = excluded.triggered,
                        filled_quantity = excluded.filled_quantity,
                        average_price = excluded.average_price, reason = excluded.reason,
                        placed = excluded.placed, changed = excluded.changed",
                )?;
                for o in &orders {
                    let r = &o.order.request;
                    save.execute(params![
                        o.order.broker_order_id.0,
                        o.order.tag.map(|t| t.to_string()),
                        code(&r.instrument.exchange),
                        r.instrument.symbol,
                        code(&r.side),
                        r.quantity,
                        code(&r.order_type),
                        code(&r.product),
                        text(r.price),
                        text(r.trigger_price),
                        r.strategy,
                        code(&o.order.status),
                        o.triggered,
                        o.order.filled_quantity,
                        text(o.order.average_price),
                        o.order.reason,
                        to_ms(o.placed),
                        to_ms(o.changed),
                    ])?;
                }
                let mut save = tx.prepare_cached(
                    "INSERT OR REPLACE INTO paper_positions (exchange, symbol, product,
                        net_quantity, average_price, realized_pnl, last_price, traded)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                for p in &positions {
                    save.execute(params![
                        code(&p.position.instrument.exchange),
                        p.position.instrument.symbol,
                        code(&p.position.product),
                        p.position.net_quantity,
                        p.position.average_price.to_string(),
                        p.position.realized_pnl.to_string(),
                        text(p.position.last_price),
                        p.traded.format("%Y-%m-%d").to_string(),
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn paper_order_by_tag(&self, tag: &OrderTag) -> StoreResult<Option<BrokerOrderId>> {
        let tag = tag.to_string();
        self.run(move |c| {
            let id = c
                .query_row("SELECT id FROM paper_orders WHERE tag = ?1", [tag], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(id.map(BrokerOrderId))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use prism_core::{
        Exchange, InstrumentKey, OrderRequest, OrderStatus, OrderType, Product, Side, Validity,
    };
    use rust_decimal_macros::dec;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        let date = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        date.and_hms_opt(hour, 0, 0).unwrap().and_utc()
    }

    fn order(id: &str, status: OrderStatus, placed: DateTime<Utc>) -> PaperOrder {
        PaperOrder {
            order: BrokerOrder {
                broker_order_id: BrokerOrderId(id.into()),
                tag: Some(OrderTag::new()),
                request: OrderRequest {
                    instrument: InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT"),
                    side: Side::Sell,
                    quantity: 75,
                    order_type: OrderType::StopLoss,
                    product: Product::Nrml,
                    price: Some(dec!(101.05)),
                    trigger_price: Some(dec!(100.50)),
                    validity: Validity::Day,
                    strategy: Some("scalp".into()),
                },
                status,
                filled_quantity: 0,
                average_price: None,
                reason: None,
                updated_at: None,
            },
            triggered: true,
            placed,
            changed: placed,
        }
    }

    fn short() -> PaperPosition {
        PaperPosition {
            position: Position {
                instrument: InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT"),
                product: Product::Nrml,
                net_quantity: -75,
                average_price: dec!(101.05),
                last_price: Some(dec!(99.95)),
                realized_pnl: dec!(-12.35),
            },
            traded: NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(),
        }
    }

    #[tokio::test]
    async fn an_order_and_its_position_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let mut o = order("paper-1", OrderStatus::Open, at(24, 5));
        store
            .save_paper(vec![o.clone()], vec![short()])
            .await
            .unwrap();
        let saved = store.load_paper(at(24, 3)).await.unwrap();
        assert_eq!(saved, (vec![o.clone()], vec![short()]));

        o.order.status = OrderStatus::Complete;
        o.order.filled_quantity = 75;
        o.order.average_price = Some(dec!(101.05));
        o.order.reason = Some("why".into());
        (o.placed, o.changed) = (at(24, 7), at(24, 6));
        store.save_paper(vec![o.clone()], vec![]).await.unwrap();
        let saved = store.load_paper(at(24, 3)).await.unwrap();
        assert_eq!(saved, (vec![o], vec![short()]));
    }

    #[tokio::test]
    async fn loading_leaves_out_finished_orders_from_before() {
        let store = Store::open_in_memory().unwrap();
        let done = order("paper-1", OrderStatus::Complete, at(23, 5));
        let open = order("paper-2", OrderStatus::Open, at(23, 5));
        let today = order("paper-3", OrderStatus::Cancelled, at(24, 4));
        let all = vec![today.clone(), done.clone(), open.clone()];
        store.save_paper(all, vec![]).await.unwrap();
        let (orders, _) = store.load_paper(at(24, 4)).await.unwrap();
        assert_eq!(orders, [open.clone(), today]);

        for o in [done, open] {
            let found = store.paper_order_by_tag(&o.order.tag.unwrap()).await;
            assert_eq!(found.unwrap(), Some(o.order.broker_order_id));
        }
        let unknown = store.paper_order_by_tag(&OrderTag::new()).await;
        assert_eq!(unknown.unwrap(), None);
    }

    #[tokio::test]
    async fn a_failed_save_writes_neither() {
        let store = Store::open_in_memory().unwrap();
        let first = order("paper-1", OrderStatus::Open, at(24, 5));
        let mut second = order("paper-2", OrderStatus::Open, at(24, 5));
        second.order.tag = first.order.tag;
        let saved = store.save_paper(vec![first, second], vec![short()]).await;
        assert!(saved.is_err());
        let loaded = store.load_paper(at(24, 3)).await.unwrap();
        assert_eq!(loaded, (vec![], vec![]));
    }
}

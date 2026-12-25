# P-13 Paper Broker v2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Paper orders rest until the live or replayed price reaches them, survive a restart, and close by themselves at square-off, session close and expiry.

**Architecture:** A pure, synchronous `Book` holds every trading rule and takes ticks and times as arguments. `PaperBroker` wraps it: it reads the feed bus in its own task, saves changes to SQLite, then sends order updates. A replay uses the same `PaperBroker` with no storage and the replayed time as its clock.

**Tech Stack:** Rust 2024, tokio, rusqlite, `rust_decimal`, chrono.

**Spec:** `docs/SPEC.md`: "Orders, paper broker and Dhan sandbox" (Paper broker), "Replay mode", "Storage and settings". Reference: OpenAlgo at `../openalgo`, commit `cc07ae8`.

## Global Constraints

- Branch `p-13-paper-broker`, stacked on `p-12-replay` (#39). Don't push to or comment on #38 or #39; a cloud session handles them. Push and open the PR only when the user asks.
- Money is `rust_decimal::Decimal`, never `f32`/`f64`. In SQLite: prices `TEXT`, times `INTEGER` UTC ms, dates `TEXT` `YYYY-MM-DD`.
- Market logic uses IST (`prism_core::ist`, `ist_date`).
- No live broker calls; tests are unit tests and never read the wall clock.
- Files with ported logic start with an attribution comment naming the OpenAlgo files; `NOTICE` lists them with `cc07ae8`. NautilusTrader is LGPL: take test ideas only, no code.
- Checks before every commit. `cargo fmt --all` first, then these two at the same time (separate target directories), then the tests:
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `(cd apps/desktop && cargo build)`
  - `cargo test --workspace` (278 tests pass before Task 1)

## Review Focus

1. **Stale first quote:** subscribing repeats an old last trade. A market order must not fill at it. (Task 3)
2. **Pre-open and post-close prints:** a 09:07 auction price or a 15:30:01 tick must fill nothing. (Task 3)
3. **Closing twice:** exiting by hand while the 15:15 closing order waits must not flip the position short. (Task 4)
4. **Disk write fails during a fill:** the fill is kept, saved on a later try, and only then announced. (Task 5)
5. **Replay started again and again:** each stopped replay's paper broker and task are freed. (Task 6)

## Files

| File | Responsibility |
| --- | --- |
| `crates/store/migrations/0005_paper.sql`, `crates/store/src/paper.rs` | New: tables, row types, `PaperStore` |
| `crates/feed/src/lib.rs` | Numbers the ticks on a bus |
| `crates/oms/src/paper/hours.rs` | New: what happens when, for an instrument and day |
| `crates/oms/src/paper/book.rs` | New: orders, positions, every rule; no async, no I/O |
| `crates/oms/src/paper/mod.rs` | Moved from `paper.rs`: `PaperBroker`, `PaperPlugin` |
| `crates/broker/src/lib.rs`, `crates/oms/src/lib.rs` | `MarketClosed`, `find_tag`, the retry check |
| `crates/engine/src/{main,replay}.rs` | Startup, shutdown, replay wiring, error code |

---

### Task 1: Paper tables and `PaperStore`

**Files:** Create `crates/store/migrations/0005_paper.sql`, `crates/store/src/paper.rs`. Modify `crates/store/src/lib.rs` (migration list, `mod paper; pub use`). Tests in `paper.rs`.

**Interfaces — Produces** (exported from `prism_store`):

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct PaperOrder {
    pub order: BrokerOrder,          // tag is None on orders Prism makes itself
    pub triggered: bool,
    pub placed: DateTime<Utc>,       // decides which day's order book shows it
    pub changed: DateTime<Utc>,      // for a fill, the time its P&L belongs to
}
#[derive(Debug, Clone, PartialEq)]
pub struct PaperPosition {
    pub position: Position,
    pub last_price: Option<Decimal>,
    pub traded: NaiveDate,           // IST day of the last fill
}
#[async_trait]
pub trait PaperStore: Send + Sync {
    /// Orders still open or placed at or after `since`, oldest first, and every position.
    async fn load_paper(&self, since: DateTime<Utc>) -> StoreResult<(Vec<PaperOrder>, Vec<PaperPosition>)>;
    /// Writes both in one transaction, replacing rows with the same key.
    async fn save_paper(&self, orders: Vec<PaperOrder>, positions: Vec<PaperPosition>) -> StoreResult<()>;
    async fn paper_order_by_tag(&self, tag: &OrderTag) -> StoreResult<Option<BrokerOrderId>>;
}
impl PaperStore for Store { … }
```

`paper_orders`: `id` (primary key), `tag` (`UNIQUE`, nullable), `exchange`, `symbol`, `side`, `quantity`, `order_type`, `product`, `price`, `trigger_price`, `strategy`, `status`, `triggered`, `filled_quantity`, `average_price`, `reason`, `placed`, `changed`. `paper_positions`: `exchange`, `symbol`, `product` (together the primary key), `net_quantity`, `average_price`, `realized_pnl`, `last_price`, `traded`. Enums are stored as their serde names, read with the `parse` helper pattern in `instruments.rs`. Validity is always DAY, so it has no column.

- [ ] **Step 1: Write the failing tests**
  - `an_order_and_its_position_round_trip`: save an SL order (`price` 101.05, `trigger_price` 100.50, `triggered: true`, a tag, a strategy) and a short position (`net_quantity` -75, `realized_pnl` -12.35, `last_price` 99.95); `load_paper` returns both equal. Save again with status `Complete`: still one row.
  - `loading_leaves_out_finished_orders_from_before`: a `Complete` and an `Open` order both placed before `since`; only the open one loads; `paper_order_by_tag` finds both, and returns `None` for an unknown tag.
  - `a_failed_save_writes_neither`: save two orders with different ids and the same tag, plus a position; it is an error, and `load_paper` returns nothing.
- [ ] **Step 2:** `cargo test -p prism-store paper` → fails to compile (`PaperStore` not found).
- [ ] **Step 3:** Write the migration, types and `impl PaperStore for Store` through `Store::run`.
- [ ] **Step 4:** `cargo test -p prism-store` → all pass.
- [ ] **Step 5:** Run the checks. Commit the spec, ticket and plan on their own first (`P-13: spec and plan for paper broker v2`), then `P-13: paper_orders and paper_positions`.

### Task 2: Numbered ticks and paper hours

**Files:** Modify `crates/feed/src/lib.rs`, `crates/symbols/src/lib.rs` (make `expiry_in_symbol` `pub`), `crates/oms/Cargo.toml` (add `prism-store`; dev: `prism-calendar`). Move `crates/oms/src/paper.rs` to `crates/oms/src/paper/mod.rs` (`git mv`). Create `crates/oms/src/paper/hours.rs`.

**Interfaces — Produces:**

```rust
// prism_feed: ticks on one bus are numbered from 1
impl FeedBus { pub fn published(&self) -> u64 }                               // 0 before the first
impl Subscriber { pub async fn recv_numbered(&mut self) -> Option<(u64, Tick)> }  // recv() stays

// prism_oms, exported
#[derive(Clone)]
pub struct PaperHours { /* Arc<MarketHours>, expiry lookup */ }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayTimes { pub open: DateTime<Utc>, pub square_off: DateTime<Utc>, pub close: DateTime<Utc> }
impl PaperHours {
    pub fn new(hours: Arc<MarketHours>,
               expiry: impl Fn(&InstrumentKey) -> Option<NaiveDate> + Send + Sync + 'static) -> Self;
    /// None on a day without a session, and after the contract's expiry day.
    pub fn day(&self, key: &InstrumentKey, date: NaiveDate) -> Option<DayTimes>;
    /// From 09:00 IST on a day with a session until its close.
    pub fn takes_orders(&self, key: &InstrumentKey, now: DateTime<Utc>) -> bool;
    /// When the contract stops trading for good; None if it never expires.
    pub fn expires(&self, key: &InstrumentKey) -> Option<DateTime<Utc>>;
}
/// The paper day `now` is in: it starts at 09:00 IST.
pub fn paper_day(now: DateTime<Utc>) -> NaiveDate;
```

Rules: `square_off` is 15:15 IST if `open <= 15:15 < close`, else `close` − 15 minutes. On a contract's expiry day `close` is the earlier of the session close and 15:30 IST (every F&O contract in the MVP is an index contract). If its expiry day has no session, `expires` is the next midnight IST. The number and the send happen under the bus's existing `latest` lock, so numbers match the order consumers see.

- [ ] **Step 1: Write the failing tests**
  - feed, `ticks_are_numbered_in_the_order_sent`: capacity 2, publish 3; `published()` is 3 and a subscriber from before gets numbers 2 and 3.
  - hours, `a_normal_day`: `NSE:INFY` on 2026-12-24: 09:15, 15:15, 15:30 IST; `NIFTY29DEC26FUT` the same day closes 15:45; 2026-12-25 is `None`.
  - `an_index_contract_stops_at_1530_on_its_expiry_day`: `NIFTY29DEC26FUT` on 2026-12-29: `close` and `expires` are 15:30, and 2026-12-30 is `None`; `NIFTY26JAN27FUT` on 2026-12-29 closes 15:45.
  - `an_evening_session_squares_off_15_minutes_before_its_close`: a test calendar with a special session 18:15 to 19:15: `square_off` is 19:00.
  - `orders_are_taken_from_0900_to_the_close`: INFY on 2026-12-24 at 08:59:59 no, 09:00:00 yes, 15:29:59 yes, 15:30:00 no; 2026-12-25 11:00 no.
  - `the_paper_day_starts_at_0900`: 2026-12-24 08:59 IST is the 23rd, 09:00 the 24th.
- [ ] **Step 2:** `cargo test -p prism-feed -p prism-oms` → fails to compile.
- [ ] **Step 3:** Implement. `hours.rs` starts with the attribution comment (`sandbox/squareoff_manager.py`, `services/contract_session.py`).
- [ ] **Step 4:** `cargo test -p prism-feed -p prism-oms -p prism-symbols` → all pass.
- [ ] **Step 5:** Run the checks; commit `P-13: number the ticks, and paper's hours`.

### Task 3: The book: resting orders, fills, changes

**Files:** Create `crates/oms/src/paper/book.rs`. Modify `crates/oms/src/paper/mod.rs` (`#[allow(dead_code)] mod book;`, removed in Task 5; move `apply_fill` and its tests into `book.rs`), `crates/broker/src/lib.rs`, `crates/engine/src/main.rs` (`oms_error`).

**Interfaces**
- Consumes: `PaperOrder`, `PaperPosition`, `PaperHours`, `prism_feed::FRESH_FOR` (60 s).
- Produces:

```rust
// prism_broker::BrokerError
#[error("{0} is not taking orders: its session is over until 09:00 on the next trading day. Replay a past session to trade now")]
MarketClosed(InstrumentKey),     // oms_error: 422 "market_closed"

#[derive(Clone)]
pub(super) struct Book { … }
/// What a call changed, by key; the caller saves these rows and announces the orders.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Changed { pub orders: Vec<BrokerOrderId>, pub positions: Vec<(InstrumentKey, Product)> }

impl Book {
    pub fn new(hours: PaperHours, orders: Vec<PaperOrder>, positions: Vec<PaperPosition>) -> Self;
    /// `after`: number of the last tick published; only later ones count for this order.
    pub fn place(&mut self, id: BrokerOrderId, tag: Option<OrderTag>, req: &OrderRequest, now: DateTime<Utc>, after: u64) -> BrokerResult<Changed>;
    pub fn modify(&mut self, id: &BrokerOrderId, updated: &OrderRequest, now: DateTime<Utc>, after: u64) -> BrokerResult<Changed>;
    pub fn cancel(&mut self, id: &BrokerOrderId, now: DateTime<Utc>) -> BrokerResult<Changed>;
    pub fn on_tick(&mut self, number: u64, tick: &Tick) -> Changed;
    pub fn by_tag(&self, tag: &OrderTag) -> Option<&BrokerOrderId>;
    pub fn order(&self, id: &BrokerOrderId) -> Option<&PaperOrder>;
    pub fn position(&self, key: &(InstrumentKey, Product)) -> Option<&PaperPosition>;
    /// Orders placed on paper day `today`.
    pub fn orders(&self, today: NaiveDate) -> Vec<BrokerOrder>;
    /// Open positions, and flat ones traded on `today`. Realised P&L from an earlier day reads as zero.
    pub fn positions(&self, today: NaiveDate) -> Vec<Position>;
}
```

A tick counts for an order when `number > after`, `open <= tick.time < close` for that day, and `tick.time > placed − 60 s`. Triggering sets the order's `after` to that tick's number, so the next tick is the first that can fill it. Orders fill in the order they were placed. A tick in session updates `last_price` on the instrument's positions whether or not an order fills. A fill on a later day than `traded` first sets `realized_pnl` to zero.

- [ ] **Step 1: Write the failing tests**, with INFY on Thu 2026-12-24 and helpers `at(h, m, s)`, `tick(price, time)`:

| Test | Asserts |
| --- | --- |
| `a_limit_fills_only_when_price_trades_through_it` | Buy 100: tick 100 leaves it open, 99.95 fills at 100. Sell 100: 100 leaves it, 100.05 fills at 100 |
| `a_market_order_fills_at_the_next_tick` | Placed with `after` 7: tick 7 nothing, tick 8 at 101 fills at 101 |
| `sl_triggers_then_rests_as_a_limit` | Buy SL trigger 100, limit 101: tick 100 triggers only; 101 leaves it; 100.5 fills at 101. Repeat with trigger = limit = 100: fills only at a later tick below 100 |
| `slm_fills_at_the_tick_after_its_trigger` | Sell SL-M 100: tick 95 (a gap through it) triggers, next tick 96 fills at 96 |
| `an_untriggered_stop_never_fills` | Buy SL trigger 105, limit 106: tick 99 leaves it open, not triggered |
| `ticks_outside_the_session_fill_nothing` | Market order placed 09:05: ticks at 09:07 and 15:30:01 leave it and `last_price` unchanged; 09:15:00 fills it |
| `an_old_trade_repeated_fills_nothing` | Market order placed 11:00:00: tick stamped 10:58:59 nothing, 10:59:30 fills |
| `a_modify_keeps_the_id_and_waits_for_a_later_tick` | New price applies, same id, `after` moves |
| `a_modify_sets_only_what_the_order_has` | Rejected: price on SL-M, trigger on LIMIT, new trigger on a triggered SL. Allowed: new limit price on a triggered SL |
| `a_finished_order_cannot_change` | After a fill, modify and cancel are `Rejected`; after a cancel, a crossing tick fills nothing |
| `a_closed_market_takes_no_orders` | 15:30:00 → `MarketClosed`, for each order type; IOC → `Rejected` |
| `cnc_sells_need_the_shares` | Hold 10: sell 11 rejected; sell 6 rests, then sell 5 rejected and 4 taken; raising the 6 to 7 by modify rejected. MIS sell with nothing held is taken |
| `a_fill_can_flip_a_position` | Long 5 at 200, sell 8 at 190: net -3, average 190, realised -50 |
| `yesterdays_realised_pnl_is_not_todays` | Realised 300 on the 23rd: `positions(24th)` shows 0 for an open NRML position and leaves out a flat one; a closing fill on the 24th counts from 0 |

  Engine, `errors_carry_a_code`: `MarketClosed` gives 422 `market_closed`.
- [ ] **Step 2:** `cargo test -p prism-oms book` → fails to compile.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p prism-oms -p prism-broker -p prism-engine` → all pass.
- [ ] **Step 5:** Run the checks; commit `P-13: a paper book whose orders wait for their price`.

### Task 4: The book: what closes by itself

**Files:** Modify `crates/oms/src/paper/book.rs`.

**Interfaces — Produces:**

```rust
pub(super) const SQUARE_OFF: &str = "AUTO_SQUARE_OFF";
pub(super) const SETTLEMENT: &str = "EXPIRY_SETTLEMENT";
impl Book {
    /// Does everything due by `now`. Calling it again changes nothing.
    pub fn advance(&mut self, now: DateTime<Utc>, after: u64) -> Changed;
}
```

In this order:
1. **MIS square-off**, from `square_off` of the position's `traded` day: cancel its instrument's open MIS orders (reason `MIS square-off`), then place one MARKET order for the whole position, strategy `AUTO_SQUARE_OFF`, unless one is open.
2. **Session close**, from `close` + `prism_feed::GRACE` (5 s) of the day an order was placed: an open `AUTO_SQUARE_OFF` order fills at `last_price`, or the average price without one; every other open order is cancelled (reason `session closed`). An MIS position past this point with no closing order gets one, filled the same way.
3. **Expiry**, from `expires` + 5 s: cancel open orders in the contract, then close the position with a completed `EXPIRY_SETTLEMENT` order at `last_price`; without one, an option (symbol ends in `CE` or `PE`) at 0 and a future at its average price.
4. Forget finished orders from earlier paper days, which stay in the store.

An order closed at step 2 or 3 has `changed` = the close or expiry time, so its P&L falls on that day. If that is an earlier paper day than `now`, `placed` is `now` and the reason is `due 24 Dec 2026, while Prism was off`. `place` and `modify` gain the square-off rule: from `square_off` to the close, an MIS order must be on the closing side with a quantity no more than the position less open MIS orders on that side. Orders with either strategy *and no tag* refuse `modify` and `cancel`.

- [ ] **Step 1: Write the failing tests**

| Test | Asserts |
| --- | --- |
| `mis_is_squared_off_at_1515` | Long 10 MIS, a resting MIS limit, a CNC limit. 15:14:59 nothing. 15:15:00: MIS limit cancelled, CNC limit open, one market sell of 10; advancing again adds none; next tick 105 closes at 105 |
| `an_evening_session_squares_off_before_its_close` | Session 18:15 to 19:15: closing order at 19:00, none at 18:59:59 |
| `without_a_tick_square_off_uses_the_last_price` | `last_price` 98: open at 15:30:04, filled at 98 at 15:30:05 |
| `after_square_off_mis_orders_may_only_reduce` | 15:20 with no MIS position: buy rejected, CNC buy taken. With the closing order open: selling 10 more is rejected, so the position ends at 0, not -10 |
| `prisms_own_orders_cannot_be_changed` | Cancel and modify of the closing order are `Rejected`; a user order with strategy `AUTO_SQUARE_OFF` and a tag can be cancelled |
| `open_orders_end_with_the_session` | INFY limit open at 15:30:04, cancelled at 15:30:05 with `session closed`; a `NIFTY26JAN27FUT` one stays until 15:45:05 |
| `an_expired_contract_settles_at_its_last_price` | `NIFTY29DEC26FUT` NRML long 75, `last_price` 24100: open at 15:30:04 on the 29th, settled at 24100 at 15:30:05 while `NIFTY26JAN27FUT` stays open |
| `the_last_tick_counts_before_settlement` | A tick at 15:29:59 fills a resting NRML order; `advance(15:30:05)` settles the new total |
| `with_no_price_an_option_settles_at_zero` | Option at 0, future at its average price (realised 0) |
| `what_was_missed_is_done_at_the_next_start` | MIS from the 24th and a contract expired on the 29th, `advance` on Wed 30th 10:00: both closed at `last_price`; `positions(30th)` has neither; `orders(30th)` shows both with their reasons |
| `a_late_start_in_the_session_uses_the_next_tick` | MIS from today, first `advance` at 15:20: closing order open, fills at the next tick |
| `cnc_and_nrml_carry_overnight` | Both unchanged after `advance` on the next trading day |

- [ ] **Step 2:** `cargo test -p prism-oms book` → the new tests fail.
- [ ] **Step 3:** Implement. Extend the attribution comment: `sandbox/squareoff_manager.py`, `position_manager.py`, `catch_up_processor.py`, `order_manager.py`.
- [ ] **Step 4:** `cargo test -p prism-oms` → all pass.
- [ ] **Step 5:** Run the checks; commit `P-13: square-off, session close and expiry settlement`.

### Task 5: `PaperBroker` on the bus and the store

**Files:** Modify `crates/oms/src/paper/mod.rs`, `crates/oms/src/lib.rs`, `crates/oms/src/active.rs` (tests), `crates/broker/src/lib.rs`, `crates/engine/src/main.rs`, `crates/engine/src/replay.rs`.

**Interfaces**
- Consumes: `Book`, `PaperStore`, `FeedBus::published`, `Subscriber::recv_numbered`.
- Produces:

```rust
impl PaperBroker {
    /// Paper on live prices: loads the saved book, does what was missed, starts its tasks.
    pub async fn open(bus: Arc<FeedBus>, hours: PaperHours, store: Arc<dyn PaperStore>) -> StoreResult<Arc<Self>>;
    /// A replay's own: id `replay`, nothing saved, the replayed time as its clock.
    pub fn for_replay(bus: Arc<FeedBus>, hours: PaperHours, day: ReplayDay) -> Arc<Self>;
    /// No tasks or storage, clock stopped at `now`: for tests, in this crate and the engine's.
    pub fn detached(now: DateTime<Utc>) -> Arc<Self>;
    /// Returns once every tick up to `number` has been handled.
    pub async fn caught_up(&self, number: u64);
    /// Saves what is not saved yet, last prices included.
    pub async fn flush(&self);
}
pub struct ReplayDay { pub open: DateTime<Utc>, pub close: DateTime<Utc>, pub ticks: u64 }

// prism_broker::ExecutionBroker, with a default of Ok(None)
/// The order this broker already holds under `tag`, if it can say without a network call.
async fn find_tag(&self, tag: &OrderTag) -> BrokerResult<Option<BrokerOrderId>>;
```

`PaperBroker::new` and `Default` go. Decisions:
- **Tasks** hold a `Weak<PaperBroker>`, since the broker holds the bus. One reads ticks; the live one also calls `advance(Utc::now(), …)` every second.
- **Placing, modifying, cancelling:** work on a clone of the book, save, then swap it in. A failed save changes nothing and answers `Rejected("could not save the order")`.
- **Ticks and `advance`:** change the book at once and add the rows to an unsaved set. Each save writes the whole set; a failed one is logged and tried again every second. `OrderUpdate`s wait for their row to be saved.
- **Last prices** alone are saved every 30 s if they changed.
- **`for_replay`:** the clock is `day.open`, then the last tick's time. Each tick calls `advance(tick.time, number)` before `on_tick`, with that tick's own number and not `published()`: a step publishes four ticks at once, and a closing order must fill at the very next one. After tick number `day.ticks` it calls `advance(day.close + GRACE)`, and the clock stays at `day.close`.
- **`Oms::submit`:** with a tag from the caller, `find_tag` runs right after the in-flight lock and before the kill switch; a hit returns `Placed::Accepted`. Paper looks in the book, then in the store.
- **Loading** uses `since` = 09:00 IST of the current paper day. Orders load with `after` 0.

- [ ] **Step 1: Write the failing tests** in `paper/mod.rs` (`detached` or `Store::open_in_memory`, driving ticks and time through private methods) and `lib.rs`
  - `a_restart_keeps_orders_positions_and_tags`: a triggered SL, a filled NRML buy with `last_price`, and tags; a second broker loaded from the same store has the same `orders()` and `positions()`, the SL fills as a limit without triggering again, and an old tag returns its id.
  - `an_update_goes_out_only_once_its_row_is_saved`: a `PaperStore` fake that fails once. A tick fills an order: `orders()` shows it complete, no update yet; after the retry the row is saved and one `Complete` update arrives.
  - `an_order_that_cannot_be_saved_is_not_placed`: `Rejected`, empty book, and the same tag places normally afterwards.
  - `placing_and_cancelling_send_updates`: `Open`, then `Cancelled`.
  - `concurrent_places_with_one_tag_make_one_order`: `tokio::join!` of two places, one id.
  - `a_fill_and_a_cancel_at_once_leave_one_outcome`: either complete with the position, or cancelled without it.
  - `flush_saves_last_prices`.
  - OMS, `a_known_tag_is_answered_before_any_check`: place with a tag, then `halt()`, then submit the same tag as MARKET with no price: same id. A new tag gets `Halted`.
- [ ] **Step 2:** `cargo test -p prism-oms` → fails to compile.
- [ ] **Step 3:** Implement. In the engine, `main` builds one `PaperHours::new(hours.clone(), |k| prism_symbols::expiry_in_symbol(&k.symbol))`, opens paper with the live bus and store before the registry, and calls `paper.flush().await` after `axum::serve` returns. `Replay::new(store, hours, paper_hours)` builds its broker with `for_replay`.
- [ ] **Step 4:** Update tests that relied on instant fills to `PaperBroker::detached(…)` at 2026-12-24 11:00 IST: `paper_fill_then_kill_switch` publishes a tick before expecting `Complete`; `a_replay_hides_the_active_broker` uses `Resting::new(REPLAY_ID)` and checks that broker's `orders` in place of the position's price; delete `market_and_slm_fill_at_the_last_price_never_the_requests` and `modify_and_cancel_reject_until_orders_can_rest`, which Task 3 replaces.
- [ ] **Step 5:** `cargo test --workspace` → all pass, with `#[allow(dead_code)]` gone from `mod book`.
- [ ] **Step 6:** Run the checks; commit `P-13: paper runs on the feed bus and survives a restart`.

### Task 6: Replay on the new broker

**Files:** Modify `crates/engine/src/replay.rs`.

**Interfaces — Consumes:** `PaperBroker::{for_replay, caught_up}`, `FeedBus::published`. `Running` keeps the `Arc<PaperBroker>`; `Replay::step` becomes `async` and awaits `caught_up(bus.published())` after releasing its locks.

- [ ] **Step 1: Write the failing tests** (candles from the existing `minutes` helper: 100/99/104/103, each later one ten higher)
  - `a_replayed_limit_fills_on_the_right_candle`: the 23rd, 3 candles. Step; place a sell limit at 122; step: open; step: complete at 122.
  - Change `its_orders_fill_in_a_book_of_its_own`: a market order after the first step is open, and complete at 110 straight after the next `step().await`, with no sleep.
  - `a_finished_replay_is_a_closed_market`: an order still resting when the last candle has played is cancelled with `session closed`; a new one gets `MarketClosed`.
  - `a_replayed_day_squares_off_too`: 375 candles; an MIS buy filled early; after all steps the position is flat and the book has an `AUTO_SQUARE_OFF` order filled at the 15:15 candle's second tick.
  - `a_stopped_replay_is_freed`: a `Weak` to its paper broker no longer upgrades once `stop` returns and the tasks have run.
- [ ] **Step 2:** `cargo test -p prism-engine replay` → the new tests fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p prism-engine` → all pass.
- [ ] **Step 5:** Run the checks; commit `P-13: replayed orders fill on the right candle`.

### Task 7: API checks and docs

**Files:** Modify `bruno/02-orders/*`, `bruno/08-replay/*`, `bruno/README.md`, `NOTICE`, `GLOSSARY.md`, `docs/SPEC.md`, `docs/TICKETS.md`.

- [ ] **Step 1: Bruno `02-orders`.** `01-place-order` accepts 200, or 422 `market_closed`, and sets `orderTaken`. The retry, order book and position book requests check the order when `orderTaken` is set: same id, listed once, status `open` or `complete`. The position book checks only the answer's shape, since the order may be waiting.
- [ ] **Step 2: Bruno `08-replay`.** After `04-market-order`, add `05-step-fills-it.yml` (`step`) and renumber the rest. The order book then expects `complete` with an `average_price`, or `cancelled` if the session had one candle.
- [ ] **Step 3: Run the collection** against `prism-engine --port 5015 --data-dir <temporary directory>`, following `bruno/README.md`. Expected: every request passes. Without stored INFY candles the replay requests check refusals only; say so in the PR. Never copy the API key into a committed file.
- [ ] **Step 4: Docs.** `NOTICE`: `crates/oms/src/paper` with its five OpenAlgo files and commit `cc07ae8`. `GLOSSARY.md`: **Square-off**, **Expiry settlement**, **Paper day**. `docs/TICKETS.md`: P-13 `Done`. `bruno/README.md`: the two changed rows and the note that a paper position lasts until a restart. Read the SPEC's paper section against the code once more.
- [ ] **Step 5:** Run the checks; commit `P-13: Bruno requests and docs`. Then superpowers:finishing-a-development-branch; ask before pushing.

# P-15 Risk Limits Implementation Plan

> **Changed after building (25 Dec 2026):** the daily loss limit moved to Phase 2 and was removed before merging. The parts below about it are in commit 26c8409.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An order that is too large is refused with the limit it broke, and a broker whose loss for the day reaches the limit turns on the kill switch.

**Architecture:** The order limits stay in `RiskLimits::check`, which now also gets the contract's lot size. The daily loss is a pure function over one broker's positions, called by one watcher task per order broker in the engine. The watcher uses the live feed bus, so a replay never reaches it.

**Tech Stack:** Rust 2024, tokio, `rust_decimal`, serde.

**Spec:** `docs/SPEC.md`, "Risk limits and kill switch". ADRs 0004 and 0005.

**Reference:** OpenAlgo at `../openalgo`, commit `cc07ae8`: `sandbox/order_manager.py` (whole lots), `services/strategy_module/engine.py::_daily_loss_breached` (realised plus unrealised against the limit, at every tick).

**Approaches:** one watcher per broker, so a slow Dhan read never delays paper's check. A single watcher for all brokers was the alternative. The loss could also be checked only when an order is placed, but the spec asks for every fill and tick.

## Global Constraints

- Branch `p-15-risk-limits`, from `p-13-paper-broker` (#42), not from P-14. A cloud session handles #42: don't push to or comment on it. Push and open the PR only when the user asks.
- Money is `rust_decimal::Decimal`, never `f32`/`f64`.
- Defaults: ₹2,00,000 order value, ₹20,00,000 futures order value, 5,000 shares, 20 lots, ₹5,000 daily loss.
- The kill switch blocks orders only: nothing here places, cancels or closes anything.
- Left out: exits while the switch is on, its reason and time, and the 09:00 reset (P-16); charges (P-17, P-18); changing limits through the API (P-19).
- Unit tests only, with no wall clock and no network.
- Ported logic gets an attribution comment and a `NOTICE` entry.
- Checks before every commit: `cargo fmt --all`, then at the same time `cargo clippy --workspace --all-targets -- -D warnings` (own target directory), `(cd apps/desktop && cargo build)` and `cargo test --workspace` (332 pass before Task 1).

## Review Focus

1. **A lost order update** (the receiver fell behind): the positions must be read again, not left as they were. (Task 3)
2. **A broker that stops answering:** its last known positions still count, and paper's check goes on. (Task 3)
3. **A position with no price**, such as after a restart: no panic, no made-up loss, and its realised P&L still counts. (Task 2)
4. **A modify that breaks a limit** the original order kept, including a part lot: refused, and the order stays as it was. (Task 1)
5. **A settings row saved by an older version:** the new limits take their defaults, never 0. (Task 1)

## Files

| File | Responsibility |
| --- | --- |
| `crates/oms/src/risk.rs` | Order limits, and what a refusal reports |
| `crates/oms/src/loss.rs` | New: P&L for the day of one broker's positions |
| `crates/oms/src/lib.rs` | Passes the lot size to the check; `Oms::check_loss` |
| `crates/broker/src/lib.rs`, `crates/symbols/src/master.rs` | `Tradability::lot_size` |
| `crates/engine/src/loss.rs` | New: the watcher task |
| `crates/engine/src/main.rs` | Error body; starts the watchers |
| `bruno/03-errors`, `bruno/05-symbols` | Checks for the refusals |

---

### Task 1: Order limits in lots, and a limit for futures

**Files:** Modify `crates/oms/src/risk.rs`, `crates/oms/src/lib.rs`, `crates/broker/src/lib.rs`, `crates/symbols/src/master.rs`, `crates/engine/src/main.rs`, `bruno/03-errors/02-*.yml`, `03-*.yml`, `bruno/05-symbols/02-search-nifty.yml`; create `bruno/05-symbols/06-part-lot-refused.yml`, `07-futures-value-over-limit.yml`.

**Interfaces**
- Produces:

```rust
// prism_broker::Tradability, a second method:
/// The contract's lot size, listed or past expiry; `None` if not listed.
fn lot_size(&self, key: &InstrumentKey) -> Option<u32>;

// prism_oms::RiskLimits, new fields:
pub max_lots: u32,                // 20
pub max_futures_value: Decimal,   // 2_000_000
pub max_daily_loss: Decimal,      // 5_000, used in Task 2
pub fn check(&self, req: &OrderRequest, last_price: Option<Decimal>, lot_size: Option<u32>) -> Result<(), RiskError>;

// prism_oms::RiskError, new variants:
Lots { lots: u32, max: u32 },
PartLot { qty: u32, lot_size: u32 },
FuturesValue { value: Decimal, max: Decimal },

/// A limit an order went over.
pub struct Exceeded { pub limit: &'static str, pub value: Decimal, pub cap: Decimal }
impl RiskError { pub fn exceeded(&self) -> Option<Exceeded>; }
```

Decisions:
- `limit` is the settings field: `max_quantity`, `max_lots`, `max_order_value` or `max_futures_value`.
- F&O means exchange `NFO`; a future is an `NFO` symbol ending in `FUT`, as in Prism's symbol format.
- Order of checks: valid, whole lots, quantity, price known, value.
- An `NFO` order with a lot size of `None` or 0 is checked against `max_quantity`.
- `submit` and `modify` both pass the lot size.
- Error body: `limit`, `value` and `cap` are added, as strings, when `exceeded()` is `Some`. `PartLot` answers 400 `invalid_request`; every other `RiskError` stays 422 `risk_limit`.

- [ ] **Step 1: Write the failing tests**
  - `risk.rs`, `each_order_limit_at_below_and_above_its_cap`, a table of (order, lot size, expected limit):
    - share: 4,999 and 5,000 at ₹10 pass; 5,001 gives `max_quantity`
    - share: 200 at ₹999.95 and at ₹1,000 pass; at ₹1,000.05 gives `max_order_value`
    - option, lot 65: 1,235 and 1,300 at ₹10 pass; 1,365 gives `max_lots`, value 21, cap 20
    - future, lot 65: one lot at ₹24,000 passes; lot 100, one lot at ₹19,999.95 and at ₹20,000 pass; at ₹20,000.05 gives `max_futures_value`
  - `risk.rs`, `a_part_lot_is_refused`: 64, 66 and 100 with lot 65 are `PartLot`; a share with lot size 1 is never one.
  - `risk.rs`, `an_unlisted_contract_counts_in_units`: `None` and `Some(0)`: 5,000 at ₹10 passes, 5,001 gives `max_quantity`.
  - `risk.rs`, extend `stored_row_with_missing_fields_takes_defaults` with the three new fields.
  - `oms/lib.rs`, `a_modify_past_a_limit_leaves_the_order_as_it_was`: an open option order of one lot, modified to 66 and then to 21 lots: both refused, and the broker's order still has 65.
  - `master.rs`, `a_contract_keeps_its_lot_size_past_expiry`: the NIFTY future gives its lot size; an unknown key gives `None`.
  - `main.rs`, extend `errors_carry_a_code`: a value refusal has `limit`, `value` and `cap`; `PartLot` is 400 `invalid_request` without them; `NoPrice` is `risk_limit` without them.
- [ ] **Step 2:** `cargo test -p prism-oms -p prism-symbols -p prism-engine` → fails to compile.
- [ ] **Step 3:** Implement. `risk.rs` names `sandbox/order_manager.py` at the whole-lot check.
- [ ] **Step 4:** `cargo test --workspace` → all pass.
- [ ] **Step 5:** Bruno: requests 02 and 03 also check `limit`, `value` and `cap`. `02-search-nifty.yml` keeps the first future's symbol and lot size in variables; `06` orders one unit more than a lot (400 `invalid_request`); `07` orders two lots at ₹24,000 (422, `max_futures_value`).
- [ ] **Step 6:** Run the checks; commit `P-15: limits in lots, and a value limit for futures`.

### Task 2: P&L for the day at one broker

**Files:** Create `crates/oms/src/loss.rs`; modify `crates/oms/src/lib.rs`.

**Interfaces**
- Consumes: `RiskLimits::max_daily_loss` from Task 1.
- Produces:

```rust
// loss.rs, exported from prism_oms
/// Realised P&L plus the open quantity valued against its average price.
pub fn day_pnl(positions: &[Position], price: impl Fn(&InstrumentKey) -> Option<Decimal>) -> Decimal;

// lib.rs
impl Oms {
    /// Turns the kill switch on if `pnl` at `broker` is a loss of the daily limit or more.
    /// True if it turned it on now.
    pub fn check_loss(&self, broker: &'static str, pnl: Decimal) -> bool;
}
```

Decisions:
- Unrealised is `(price - average_price) * net_quantity`, which is right for shorts too.
- `check_loss` does nothing while the switch is already on. It logs broker, loss and limit at `warn`.
- A limit of 0 turns the switch on at the first loss, not at a P&L of 0.

- [ ] **Step 1: Write the failing tests**
  - `day_pnl_is_realised_plus_unrealised`: realised -1,000, long 100 at ₹50 priced ₹45: -1,500. Short 100 at ₹50 priced ₹45: +500.
  - `a_position_without_a_price_counts_only_what_it_realised`.
  - `a_flat_position_counts_what_it_realised`.
  - `the_switch_turns_on_at_the_limit`: -4,999.95 no; -5,000 yes; -5,000.05 yes; +6,000 no.
  - `an_unrealised_loss_alone_turns_it_on`.
  - `turned_off_while_still_over_it_turns_on_again`: `check_loss`, `resume`, `check_loss`: true both times, and `is_halted` at the end.
  - `a_limit_of_zero_allows_a_flat_day`: 0 no, -0.05 yes.
- [ ] **Step 2:** `cargo test -p prism-oms loss` → fails to compile.
- [ ] **Step 3:** Implement. `loss.rs` names `services/strategy_module/engine.py`.
- [ ] **Step 4:** `cargo test -p prism-oms` → all pass.
- [ ] **Step 5:** Run the checks; commit `P-15: a loss at the daily limit turns the kill switch on`.

### Task 3: Watching it live

**Files:** Create `crates/engine/src/loss.rs`; modify `crates/engine/src/main.rs`.

**Interfaces**
- Consumes: `day_pnl` and `Oms::check_loss` from Task 2; `FeedBus::{subscribe, latest}`; `prism_oms::READ_DEADLINE`.
- Produces:

```rust
/// Checks `broker`'s P&L for the day at every tick of what it holds, every order update and every 15 s, while `in_use`.
pub async fn watch(
    broker: Arc<dyn ExecutionBroker>,
    bus: Arc<FeedBus>,
    in_use: impl Fn() -> bool,
    check: impl Fn(&'static str, Decimal),
);
```

Decisions:
- One task per plugin whose `execution()` is `Some`. Paper is always in use; any other only while it is `Oms::usual_broker()`, also during a replay.
- A tick of something the broker does not hold is skipped without any work.
- Prices are `FeedBus::latest`, however old: an old price is a better guess than none.
- A read has `READ_DEADLINE`. On failure the last positions stay, logged at `debug`.
- A broker no longer in use forgets its positions, and reads them again when it is back.
- `Lagged` on order updates counts as an update. If the update channel closes, the 15 s reads go on.

- [ ] **Step 1: Write the failing tests** (paused clock; a fake broker as in `feed.rs`; `check` records its calls)
  - `a_tick_checks_what_is_held`: long 100 INFY at ₹1,500, tick ₹1,450: a check with -5,000. A TCS tick causes none.
  - `a_fill_is_counted_at_once`: a new position and an order update: checked before the next 15 s read.
  - `missed_updates_still_read_the_positions`: more updates than the channel holds, then the new position is counted.
  - `positions_are_read_every_15_seconds_without_updates`.
  - `a_broker_that_cannot_be_read_keeps_its_positions`: for an error and for a read that never answers; the next tick still counts them.
  - `a_broker_not_in_use_is_not_read_or_checked`: and it is read again within 15 s of coming back.
  - `each_broker_is_checked_alone`: two brokers at -3,000 each: no check is below -3,000.
- [ ] **Step 2:** `cargo test -p prism-engine loss` → fails to compile.
- [ ] **Step 3:** Implement, and start the watchers in `main.rs` after `state` is built.
- [ ] **Step 4:** `cargo test --workspace` → all pass.
- [ ] **Step 5:** Run the checks; commit `P-15: the daily loss is checked at every tick and fill`.

### Task 4: Docs

**Files:** Modify `NOTICE`, `docs/TICKETS.md`, `docs/SPEC.md`.

- [ ] **Step 1:** `NOTICE`: `crates/oms` (whole lots from `sandbox/order_manager.py`, the daily loss rule from `services/strategy_module/engine.py`, `cc07ae8`).
- [ ] **Step 2:** `docs/TICKETS.md`: P-15 is `Done`. The P-16 row gains "exits also pass the order limits, so a large position can always be closed". The P-18 row gains "the daily loss limit uses net P&L". The P-19 row gains "a changed risk limit applies without a restart".
- [ ] **Step 3:** Run the Bruno collection against a throwaway engine, with its own data directory and port, never the user's.
- [ ] **Step 4:** Read the spec section against the code once more. Run the checks; commit `P-15: docs`. Then the whole-branch review and superpowers:finishing-a-development-branch; ask before pushing.

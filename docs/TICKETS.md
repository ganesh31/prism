# Prism MVP tickets

43 tickets in six milestones, in build order, P-16 since moved to Phase 2, P-17 and P-33 dropped, and P-12 taken out again by P-45; each names the spec section it implements and the tickets it waits on.

## M1 · Foundations

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-01 | Rename packages to `prism-*` (directories keep short names; app becomes `prism-desktop`, binary `prism`); remove the Kite crate, the live Dhan URL and `config.toml`; update README, NOTICE and the repository URL | Overview; Decision log | — | Done |
| P-02 | Broker plugin model: `BrokerPlugin` descriptor, capabilities, session status, registry, `HistorySource` trait, `modify_order`, `OrderUpdate` stream, engine-owned client order ids with duplicate check | Broker plugins and picker; Orders | P-01 | Done |
| P-03 | `prism-store` crate: SQLite with migrations, `candles` behind a CandleStore trait, `settings`; OS data directory and `--port`/`--data-dir` flags. Other tables arrive with P-06, P-13 and P-24 | Storage and settings | P-01 | Done |
| P-04 | `SecretStore` (keychain and in-memory), local API key, `prism-engine secrets` subcommand, redaction; refuse to start without a keychain | Broker login and secrets | P-01 | Done |
| P-05 | Broker picker (engine only): data and order slots, switch without restart, paper as an order broker | Broker plugins and picker | P-02, P-03, P-04 | Done |
| P-34 | CI: fmt, clippy, tests, build on Windows, macOS, Linux; then require the checks on `main` | Testing and release | P-01 | Done |

**Build order:** P-01, then P-34, then P-02, P-03 and P-04 in any order, then P-05.

**GitHub issues:** P-01 #2, P-34 #3, P-02 #4, P-03 #5, P-04 #6, P-05 #7.

**M1 is done when:**

1. CI passes on Linux, macOS and Windows: fmt, clippy, tests and the desktop build.
2. A fresh `prism-engine` run creates its API key in the keychain and the SQLite database in the OS data directory, and refuses to start when no keychain is available.
3. With `curl` and the key, a paper order is placed and shows in the order book with an engine-made UUIDv7 id; sending the same `client_order_id` again returns the same order.
4. `prism-engine secrets set`, `list` and `delete` work, and no secret appears in logs, files or SQLite.
5. Picker unit tests pass: only capable brokers are offered, switching keeps old orders visible, and paper works with a fake data feed.

Criteria 3 and 5 describe M1 as built (P-05). P-37 (ADR-0004, ADR-0005) replaces both in M3: the order book comes from the broker and a retry is deduped by its order tag, and the slot picker becomes the active broker plus paper mode; P-37's acceptance tests are in its issue (#15).

**Known gap:** the Dhan sandbox placed no real orders in M1, because its security ids come from the symbol master. P-06 supplies the ids; orders still go to paper on a fresh engine until the active broker can be chosen through the settings API (P-19).

## M2 · Data

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-06 | Symbol master: Nuvama and Dhan loaders in OpenAlgo's symbol format, join on exchange token (Dhan wins on lot and tick size), NIFTY and BANKNIFTY indices as data only, 08:00 IST refresh, search and `GET /api/v1/search` | Symbol master | P-03 | Done |
| P-38 | Market calendar: `calendar/nse.toml` of holidays and special sessions, seeded from OpenAlgo's 2026 data; trading day and session times | Feed bus and candles | P-03 | Done |
| P-07 | Nuvama guided login: `nuvama.api_key` and `nuvama.api_secret`, vendor session, request id, session in keychain, `prism-engine login nuvama`, `/nuvama/callback` bound to a one-time pending login (10 min) | Broker login and secrets | P-04 | Done |
| P-08 | Nuvama live ticks: TCP feed, whole symbol set in one batched request, 30 s heartbeat, reconnect after 180 s of silence with backoff | Nuvama data | P-02, P-07, P-38 | Done |
| P-09 | Nuvama history: up to 60 days 1m and 5 years daily, newest first, bar-close to bar-start, gap fill, fallback warning, `GET /api/v1/history` | Nuvama data | P-03, P-06, P-07 | Done |
| P-10 | Feed bus and latest-price map; latest price values MARKET and SL-M orders in the risk checks | Feed bus and candles | P-02 | Done |
| P-11 | Candle builder: 1m from ticks (history wins for finished minutes), N from 1 minute to a full session (375 cash, 390 F&O) from 1m, daily | Feed bus and candles | P-10, P-03, P-38 | Done |
| P-12 | Taken out again by P-45 (1 Jan 2027). Was replay: the chart's symbol, a stored session, 1× to 60×, pause, step, four ticks per candle, its own paper broker, forced paper mode; replayed prices never value an ordinary order after replay ends | Feed bus and candles | P-11 | Done |
| P-45 | Charts straight from Nuvama, nothing stored: take out replay (engine, orders, app, Bruno), the candle store with its two tables, and the candle builder with the `/ws` `candle` message; `GET /api/v1/history` answers page by page from Nuvama's 1m, 5m, 15m and daily candles, as far back as it has them, with `older` in place of `filling` and `not_logged_in` without a login (ADR-0007) | Nuvama data; Feed bus and candles; Engine API | P-09, P-12, P-24 | Done |

**Build order:** P-06, P-07, P-10 and P-38 in any order; then P-08 and P-09; then P-11; then P-12; P-45 before the chart (P-25). P-07, P-08 and P-09 each wait on answers recorded once from a real Nuvama account (an API Connect app with its redirect URL set to `http://127.0.0.1:5005/nuvama/callback`), redacted into `testdata/nuvama/`.

**GitHub issues:** P-06 #20, P-38 #21, P-07 #22, P-08 #23, P-09 #24, P-10 #25, P-11 #26, P-12 #27.

**M2 is done when:**

1. Searching "INFY" or "NIFTY" through `/api/v1/search` in Bruno returns joined instruments with lot and tick sizes, and an expired contract can't be ordered.
2. `prism-engine login nuvama` completes the browser login and stores the session in the keychain; a stale or second callback is refused.
3. Live NIFTY ticks reach the feed bus and the latest-price map updates; cutting the network reconnects the feed.
4. `/api/v1/history` returns 1m and daily candles for INFY in Bruno, and a second call fetches only the gap.
5. Unit tests build 1m, 3m and 75m candles from a recorded tick file, and replaying a stored session reproduces its candles.

Criteria 4 and 5 describe M2 as built. P-45 replaces both: every call is answered from Nuvama, and there is no replay.

## M3 · Orders, risk and P&L

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-37 | Broker's order book is the record (ADR-0004, ADR-0005): remove the OMS order book; orders named `(broker, orderid)`; order tag sent as `correlationId` and looked up before a retry; `unknown` answer; the slot picker becomes the active broker plus paper mode, saved as the `broker` row; an update applies only to its own broker's orders | Orders; Broker plugins and active broker | P-05 | Done |
| P-13 | Paper broker v2: resting orders, trade-through fills, SL and SL-M triggers, market fills, restart recovery of paper's own book with each order's tag, so dedupe survives a restart; day reset; MARKET and SL-M fill at the next tick's last price, as the spec says, instead of at once at the latest price; MIS square-off and expiry settlement, ported from OpenAlgo's sandbox; a replayed limit order fills on the right candle (moved from P-12); a retry with the tag of an order paper already holds returns that order before the price and risk checks, which could refuse it once the price is stale or over the limit | Orders | P-10, P-03, P-37 | Done |
| P-14 | Dhan sandbox adapter: modify, order-book polling for updates (in-memory last poll only), lookup by order tag, orders placed outside Prism shown, security id from the symbol master; order and position rows named through Dhan's `securityId`, as OpenAlgo does, since its F&O names differ from ours and those contracts get no live prices; an order that fills between the separate reads of orders and positions keeps its live prices; a Dhan F&O row passes the lot checks on a modify; `updated_at` from Dhan's `updateTime` (UTC); a position without `costPrice` shows no P&L; a time limit on Dhan's HTTP requests, since one that never answers holds up a broker switch | Orders | P-06, P-37 | To do |
| P-15 | Risk limits: order value (futures have their own limit), quantity in shares or lots, whole lots only. The daily loss limit moved to Phase 2 | Risk limits and kill switch | P-13 | Done |
| P-16 | Moved to Phase 2, with the daily loss limit from P-15 (25 Dec 2026); the manual switch stays as it is. Kill switch: manual and automatic, covers the active broker and paper, cancels and exits allowed, 09:00 reset; exits also pass the order limits, so a large position can always be closed; the 09:00 reset reads the positions again first, so yesterday's loss cannot turn the switch back on | Risk limits and kill switch | P-15 | Phase 2 |
| P-17 | Dropped on 25 Dec 2026: Prism calculates no charges, the broker handles them. Was: dated Dhan rate file, per-fill breakdown for four segments | P&L | P-13 | Dropped |
| P-18 | P&L per broker, before charges: realised, unrealised, day total; storing fills for the tax ledger moved to Phase 2 | P&L | P-13 | Done |
| P-40 | Exact prices from JSON numbers: broker prices sent as numbers become `Decimal` without passing through `f64` (for example `serde_json`'s `arbitrary_precision`, which changes numbers in every crate, so check them all) | P&L | P-08 | To do |
| P-41 | Best bid and ask on ticks where Nuvama sends them: `bPr` and `aPr` in the `quote` type, zero for an index | Nuvama data | P-08 | To do |

**Build order:** P-37 first: it replaces the M1 OMS order book and slot picker (ADR-0004, ADR-0005) before the paper broker and Dhan adapter build on them.

**GitHub issues:** P-37 #15.

## M4 · Engine API

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-19 | REST endpoints and error codes (search and history come from P-06 and P-09), including `broker_not_active` and switching the active broker with the open-orders warning; a changed risk limit applies without a restart; modify checks the kill switch again after reading the order book; `placeorder` takes OpenAlgo's JSON numbers and refuses part quantities | Engine API | P-37, P-13, P-15 | Done |
| P-20 | WebSocket `/ws`: tick, candle, order, position, risk, status; subscribing changes the live feed's symbols at once | Engine API | P-10, P-13 | Done |
| P-21 | Login API for the app: list the brokers with their login state (`GET /api/v1/brokers`); the callback page sends you back to the app (starting a login, following it and confirming its account, `/api/v1/login/{broker}`, and the Nuvama callback are built in P-07) | Broker login and secrets | P-07 | Done |

## M5 · Desktop app

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-22 | Workspace of widgets (ADR-0006): move, split, tab, resize, close, add, pop out and back, link colours, saved layout; placeholder widgets; app tests in CI | Desktop app and watchlists | P-01 | Done |
| P-43 | Engine connection: use a running engine or start the bundled one, stop it on close, status in the bar with a Start button, one `/ws` connection for all widgets; `scripts/` signs the app `prism` on macOS as it does the engine | Desktop app and watchlists | P-22, P-20 | Done |
| P-23 | The start screen: choose paper trading or an order broker each time the app opens, with the open-orders warning, then the Nuvama login (start, wait, confirm the account) or no live prices. The bar: where orders go with a Switch button, live prices, the kill switch with its shortcut and a strip in every window. The `/ws` `status` says the saved `active` broker and `paper_mode` | Desktop app and watchlists | P-43 | Done |
| P-39 | Feed status shown: Nuvama's feed state (idle, connected, reconnecting), which the `/ws` `status` message already has, reaches `/health`, and the app shows "Feed reconnecting" in place of "Live prices" while the feed is down | Nuvama data; Engine API | P-08, P-20, P-23 | To do |
| P-44 | The active chart in place of link colours, as in OpenAlgo: a watchlist drives the chart last clicked, in any window, with a frame on it; symbol sync in the bar; layouts saved with colours keep opening | Desktop app and watchlists | P-22, P-23 | Done |
| P-24 | Watchlist widget: named lists, 50-symbol cap, two starter lists, change since the previous close, first prices from Nuvama’s “Nifty 500” group, search to add, reorder; several at once, each with its list, all driving the active chart; asks again for symbols the engine refused while it had no symbol master, and shows a symbol download that failed (`symbols.error` in the `/ws` `status`) | Desktop app and watchlists | P-43, P-06, P-44 | Done |
| P-25 | Chart widget: candles, axes, crosshair, pan and zoom, live updates, load more history, buttons for 1m, 5m, 15m, 1h and 1D; several at once, each with its symbol; crosshair, time range and interval in the chart sync menu; then try the active chart and symbol sync (P-44) with real charts and adjust them if needed | Chart | P-43, P-20, P-44, P-45 | To do |
| P-46 | One explicit type for each state the app now spreads over several fields, with nothing you see changed: the start screen (`start.rs`: `again`, `choosing`, `pending`, `request`, `offering`) and the link to the engine (`link.rs`: `engine`, `answered`, `hangs`, with `may_start` and `given_up`). Combinations that mean nothing, such as a hanging engine that was never started, can then not be written | Desktop app and watchlists | P-23, P-43 | To do |
| P-26 | Custom minutes: a box beside the timeframe buttons, from 1 minute to a full session. The timeframe remembered per symbol was dropped on 2 Jan 2027 | Chart | P-25, P-11 | Done |
| P-27 | `prism-indicators` crate and panes: volume, SMA, EMA, VWAP, RSI, MACD | Chart | P-25 | To do |
| P-28 | Order lines, position line, fill markers | Chart trading | P-25, P-20 | To do |
| P-29 | Click to order: side rules, modifiers, mini ticket (one in the whole app), one-click mode with its toggle in the bar, its first-time warning and where it is saved (moved from P-23), market buttons | Chart trading | P-28 | To do |
| P-30 | Drag to modify, × to cancel, exit position | Chart trading | P-28 | To do |
| P-31 | Orders, positions with P&L, and trades: three widgets, one of each | Desktop app and watchlists | P-43, P-18 | To do |
| P-32 | Settings: default quantity, SL offset, risk limits (the active broker and paper mode moved to P-23's start screen) | Desktop app; Broker plugins | P-43, P-37 | To do |
| P-42 | Set broker keys and tokens from the app: Nuvama's API key and secret and the Dhan sandbox client id and token go from the settings screen to the engine, which stores them in the keychain and uses them without a restart. Design first: how a secret gets from the app to the engine | Broker login and secrets | P-21, P-32 | To do |
| P-33 | Dropped on 1 Jan 2027 with replay (P-45). Was: replay controls and REPLAY banner; warns about open orders before a replay starts | Feed bus and candles | P-12, P-25 | Dropped |

## M6 · Release

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-35 | Installers on each tag: .dmg, .msi, AppImage, engine bundled | Testing and release | P-34, P-43 | To do |
| P-36 | Pre-release checklist and README install steps | Testing and release | P-35 | To do |

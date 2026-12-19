# Prism MVP spec

Dec 19, 2026 · @Yuvasri

## Overview

Prism MVP is a desktop app for NSE equity and index F&O where you trade from the chart, with live Nuvama data and orders sent to a paper broker or the Dhan sandbox. No real money moves in the MVP. It is AGPL-3.0, built in Rust with GPUI Kit, and runs on Windows, macOS and Linux.

**Goals**

- Trade from a GPU-drawn chart: click a price to order, drag the order line to modify, cancel from the line.
- Use real market data with no real money at risk.
- Show net P&L after charges, so paper results look like real ones.
- Ship installers for all three operating systems.

**Done when**

- [ ] On a trading day, logging in to Nuvama and the Dhan sandbox takes under 2 minutes and live ticks move the chart.
- [ ] Limit, SL, SL-M and market orders placed from the chart work on paper and in the Dhan sandbox: each open order shows as a line, moves when dragged, and clears when filled or cancelled.
- [ ] Net P&L after Dhan charges matches a hand calculation for 10 sample trades.
- [ ] Hitting the daily loss limit blocks new orders.
- [ ] After market hours, a past session replays and paper chart trading works on it.
- [ ] Tagging a release builds installers for Windows, macOS and Linux.

## Decision log

All MVP decisions were settled in the grill session on 19 Dec 2026; changing one means updating the matching spec below.

| Area | Decision |
| --- | --- |
| Market data | Nuvama: live ticks over WebSocket, history from its charts endpoint |
| History fallback | If the charts endpoint fails, use stored candles plus live ticks and show a warning |
| History depth | First open of a symbol fetches 60 days of 1m and 5 years of daily candles. Everything is stored in SQLite; candles sit behind a CandleStore trait so a DuckDB store can replace it in Phase 2, with backtesting |
| Orders | Paper broker and Dhan sandbox only; no live orders in the MVP. Brokers are plugins; you pick the data broker and the order broker, or one broker for both |
| Hosting | Engine and app both on the laptop; VPS arrives with live trading |
| Instruments | NSE equity, plus NIFTY and BANKNIFTY futures and options |
| Symbols | One master joining Nuvama and Dhan contract files on the NSE exchange token, refreshed daily |
| After hours | Replay mode: a past session at a chosen speed, with paper chart trading |
| Timeframes | Any number of minutes built from 1m candles, plus daily |
| Indicators | Volume, SMA, EMA, VWAP, RSI, MACD |
| Chart order types | Limit, SL, SL-M, and market from a chart button |
| Click flow | Mini ticket by default; one-click trading is a setting, off by default |
| Default quantity | Set per symbol; F&O in lots; editable in the mini ticket |
| Paper fills | A limit fills only when price trades through it |
| P&L | Gross and net after charges; paper uses Dhan’s charges |
| Risk limits | Max order value, max quantity, max daily loss |
| Kill switch | Blocks new orders only; open orders and positions stay |
| Login | Guided manual login each morning; no stored TOTP secrets |
| Secrets | OS keychain |
| Watchlists | Multiple named lists, up to 50 symbols each |
| Charts on screen | One |
| Operating systems | Windows, macOS, Linux |
| Testing | Unit tests |
| Release | GitHub Releases installers built by CI on each tag |
| Name | Prism |

## Architecture

The engine and the app both run on your laptop: the data broker feeds prices through one feed bus, and every order passes the OMS risk checks before it reaches the order broker or the paper broker.

```
                    ┌──────────────── Engine (laptop, 127.0.0.1) ────────────────┐
 Data broker  ───▶  │ Data plugin ──▶ Feed bus ──▶ History store (SQLite,         │
 (Nuvama, MVP)      │ (ticks+history)   ▲  │       CandleStore trait)            │
                    │                   │  ▼             │                       │   REST + WebSocket
                    │              Replay ◀──────────────┘                       │ ◀──────────────▶  Desktop app (GPUI Kit)
                    │                                                            │                   chart + chart trading,
 Order broker ◀───  │ Order plugin ◀── OMS + risk (limits, kill switch)          │                   watchlists, positions,
 (Dhan sandbox)     │                     │                                      │                   guided broker login
                    │ Paper broker ◀──────┘        Broker picker (data/order)    │
                    └────────────────────────────────────────────────────────────┘
```

In the MVP the picker’s data slot holds Nuvama and its order slot holds the Dhan sandbox or Paper; a broker that supports both can fill both slots once its plugin is complete.

## Broker plugins and picker

Every broker is a plugin that declares what it can do, and you pick which broker supplies data and which places orders; once a broker supports both, one pick runs everything, as in OpenAlgo.

**Capabilities** a plugin declares: `live_data`, `history`, `orders`, `sandbox`, `order_updates`. The engine only offers a broker in a slot it supports.

**Picker**

- Settings has two slots, **Data broker** and **Order broker**, plus a **Use one broker for both** switch that greys out brokers lacking either capability.
- Changing a slot needs that broker logged in; the engine then rebuilds the feed or the order route without restarting.
- Orders already open at the old order broker stay there and remain visible; the app warns before switching while orders are open.
- Paper trading is its own entry in the Order broker slot and works with any data broker.

**Plugin shape:** one crate per broker (`prism-broker-<name>`) implementing `MarketData`, `HistorySource` and `ExecutionBroker` as far as it can, plus its own login flow and symbol-file loader for the symbol master.

**MVP coverage**

| Broker | Live data | History | Orders |
| --- | --- | --- | --- |
| Nuvama | MVP | MVP | Phase 2 |
| Dhan | Phase 2 | Phase 2 | MVP (sandbox) |
| Kite | Phase 2 (paid plan) | Phase 2 (paid plan) | Phase 2 |
| Paper | — | — | MVP |

**Acceptance:** unit tests check that the picker only offers capable brokers, that switching the order broker leaves old orders visible, and that paper works with the Nuvama feed.

## Symbol master

One instruments table maps every NSE equity and NIFTY or BANKNIFTY contract to both brokers, joined on exchange and exchange token.

- **Sources:** Nuvama’s instruments file and Dhan’s scrip master CSV, downloaded when the engine starts if the stored copy is older than today.
- **Join:** on exchange plus exchange token. A row found on one side only is kept and flagged `data_only` or `orders_only`; a `data_only` symbol can be charted but not traded.
- **Fields:** canonical symbol (OpenAlgo’s common format), exchange (NSE or NFO), token, ISIN for equity, instrument type, expiry, strike, option type, lot size, tick size, Nuvama id, Dhan security id.
- **Scope:** NSE EQ series, and NFO contracts whose underlying is NIFTY or BANKNIFTY.
- **Storage:** SQLite table `instruments`, swapped in one transaction; the old copy stays until the new one has loaded.
- **Search:** prefix and fuzzy match on symbol and company name, under 50 ms on the full table.
- **Failure:** if a download fails, keep yesterday’s table and warn in the app; contracts past expiry cannot be ordered.

**Acceptance:** unit tests join sample files from both brokers; lot size and tick size are correct for five known contracts; an expired contract is rejected.

## Nuvama data and history store

A `prism-broker-nuvama` crate implements `MarketData` for live ticks and a `HistorySource` for candles, ported from OpenAlgo’s Nuvama plugin with credit in NOTICE.

**Live ticks**

- Subscribe and unsubscribe by instrument; the engine keeps one subscription per symbol however many views use it.
- Each tick carries last price, volume, timestamp, and best bid and ask where Nuvama sends them.
- On disconnect, reconnect with backoff (1, 2, 4 … 30 s) and resubscribe; the app shows “Feed reconnecting” while down.
- No ticks for 30 s during market hours counts as a stall and triggers a reconnect.

**History**

- First open of a symbol fetches 60 days of 1m candles and 5 years of daily candles, paging backwards through the charts endpoint.
- Later opens fetch only the gap since the last stored candle.
- Candles are written through the CandleStore trait into SQLite table `candles` (instrument, timeframe `1m` or `1D`, time, OHLCV), primary key on the first three; a re-fetch overwrites the same rows.
- Pace requests to stay under the endpoint’s limits; back off on HTTP 429.

**Fallback:** if the charts endpoint errors or returns nothing, the chart uses stored candles plus live ticks and shows “History unavailable, showing stored data”. Nothing blocks.

**Acceptance:** unit tests decode recorded tick and candle payloads; gap fill adds no duplicates; a failed history call leaves stored candles readable.

## Feed bus, candles and replay

Every tick, live or replayed, flows through one feed bus, so the chart, the paper broker and the risk checks see the same prices.

**Feed bus**

- A tokio broadcast channel of ticks, plus a `latest price` map per instrument.
- Consumers: candle builder, paper broker, risk checks, the app’s WebSocket.
- A slow consumer drops old ticks rather than blocking the feed, and logs how many it dropped.

**Candle builder**

- Builds 1m candles from ticks, aligned to IST minutes from 09:15; writes each finished candle to the history store.
- Any N-minute timeframe is built from stored 1m candles on request, aligned to 09:15 (so 75m gives 09:15 to 10:30).
- Daily candles come from Nuvama’s daily history; today’s daily candle updates from ticks.

**Replay mode**

- Available any time; the default when the market is closed.
- Pick a past session from stored 1m candles, then play at 1×, 5×, 20× or 60×, pause, or step one candle.
- Each 1m candle becomes four synthetic ticks (open, high, low, close in the order the candle’s direction implies), so paper orders fill as they would live.
- Only the paper broker accepts orders in replay; Dhan is disabled and the app shows a REPLAY banner.

**Acceptance:** unit tests build 1m, 3m and 75m candles from a recorded tick file; replay of a known session reproduces its stored candles; a replayed limit order fills on the right candle.

## Chart

One candlestick chart, drawn on a GPUI canvas, holds price, volume and up to two indicator panes, and stays smooth at 60 fps while ticks arrive.

**Display**

- Candles, a price axis on the right, a time axis in IST with market-hours gaps collapsed.
- Crosshair with price, time and OHLCV readout; last price line with its value on the axis.
- Pan by drag, zoom by scroll or pinch, auto-fit on double-click; the latest candle stays in view until you pan away.
- Loads more history when you pan past the first stored candle.

**Timeframes:** a picker with 1m, 5m, 15m, 1h and 1D, plus a box to type any number of minutes; the choice is remembered per symbol.

**Indicators**

| Indicator | Where | Settings |
| --- | --- | --- |
| Volume | Pane under price | none |
| SMA | Price overlay | period (default 20), any number of lines |
| EMA | Price overlay | period (default 20), any number of lines |
| VWAP | Price overlay, intraday only | resets at 09:15 |
| RSI | Own pane | period 14, levels 30 and 70 |
| MACD | Own pane | 12, 26, 9 |

Indicators are computed in the engine-independent `prism-indicators` crate, updated incrementally on each tick, and saved per symbol.

**Acceptance:** unit tests match each indicator against reference values for a fixed candle series; custom timeframes align to 09:15.

## Chart trading

Every order can be placed, changed and cancelled on the chart, and every order and position is drawn there, whichever screen it came from.

**Actions**

| Action | How | Result |
| --- | --- | --- |
| Limit order | Click a price | Below last price: buy limit; above: sell limit |
| Stop-loss (SL) | Shift + click a price | Above last price: buy SL; below: sell SL; limit = trigger ± a set number of ticks (default 2) |
| Stop-loss market (SL-M) | Alt + click a price | Same sides as SL, trigger only |
| Market order | Buy or Sell button on the chart | Sent at market with the default quantity |
| Modify | Drag an order line | Price changes on release; an SL keeps its trigger-to-limit gap |
| Cancel | × on an order line | Cancels that order |
| Exit position | × on the position line | Market order for the open quantity, after a confirm |

**Mini ticket:** with one-click off (the default), each click opens a small ticket at the cursor, pre-filled with side, type, price and the symbol’s default quantity. Enter sends, Esc closes. With one-click on, the order goes at once; the setting shows a warning the first time it is turned on.

**What is drawn**

- Open orders: a line per order, labelled side, type, quantity and price; buy in one colour, sell in another; pending changes shown dashed until the broker confirms.
- Position: a line at the average price with quantity and live net P&L.
- Fills: an arrow on the candle where each fill happened.

**Rules**

- Prices snap to the instrument’s tick size; F&O quantities are whole lots.
- Every action goes through the engine’s risk checks; a rejection shows as a toast with the reason and the line returns to where it was.
- A drag that the broker rejects snaps the line back.
- Lines update from the engine’s order-update stream, not from the click, so the chart always shows the broker’s state.

**Acceptance:** unit tests cover click-to-side rules, tick snapping, lot rounding and drag-to-modify maths; a scripted paper session places, drags and cancels each order type.

## Orders, paper broker and Dhan sandbox

Orders follow one lifecycle whichever broker gets them, and the engine pushes every change to the app as it happens.

**Order lifecycle:** `pending` (sent, not yet acknowledged) → `open` → `complete`, `cancelled` or `rejected`. An SL or SL-M sits in `open` with a trigger until price reaches it. A modify keeps the same order id.

**Broker trait changes**

- Add `modify_order(id, price, trigger_price, quantity)` to `ExecutionBroker`.
- Add an order-update stream: each broker emits `OrderUpdate` events (status, filled quantity, average price, reason).
- Every order carries a client order id, so a retried request never places a second order.

**Paper broker**

- Orders rest on a book until prices from the feed bus reach them.
- Buy limit fills when a trade prints below the limit; sell limit when one prints above it. Fill price is the limit.
- SL triggers when price trades at or through the trigger, then behaves as a limit; SL-M triggers the same way and fills at the next tick.
- Market orders fill at the next tick’s last price.
- F&O and equity follow the same rules; no partial fills in the MVP.
- State survives an engine restart (stored in SQLite); paper day resets at 09:00 IST, keeping CNC and NRML positions overnight and closing nothing automatically.

**Dhan sandbox**

- Same adapter as live Dhan, pointed at the sandbox URL with sandbox credentials.
- Order updates by polling the order book every 2 s if the sandbox has no push feed.
- Symbols map through the symbol master’s Dhan security id.

**Acceptance:** unit tests cover every lifecycle transition, trade-through fills, SL triggers, modify keeping the id, restart recovery, and Dhan payload mapping for all four order types.

## Risk limits and kill switch

Three limits are checked on every new order and every modify, before anything reaches a broker; breaching the daily loss limit turns on the kill switch.

| Limit | Default | Checked on | Value used |
| --- | --- | --- | --- |
| Max order value | ₹2,00,000 | New order, modify | Quantity × limit price; for market and SL-M, quantity × last price |
| Max quantity | 5,000 shares or 20 lots | New order, modify | Order quantity |
| Max daily loss | ₹5,000 | Every fill and every tick | Realised + unrealised net P&L for the day |

- Limits are set in the app’s settings and stored by the engine; changing one while the kill switch is on does not turn it off.
- A rejected order returns the limit name, the value and the cap, shown in the app’s toast.
- Market and SL-M orders with no known last price are rejected.

**Kill switch**

- Turned on by hand from the app’s toolbar, or automatically when the day’s net loss reaches the daily limit.
- While on: new orders and modifies are rejected; cancels and exits still go through, so you can always reduce risk.
- Open orders and positions are left as they are.
- Stays on until turned off by hand; resets with the trading day at 09:00 IST.
- Shown as a red banner in the app with the reason and the time it turned on.

**Acceptance:** unit tests cover each limit at, below and above its cap; the daily loss trigger fires on an unrealised loss; cancels pass while the switch is on.

## Charges and P&L

Every fill is charged with Dhan’s rates for its segment, so each position shows gross P&L, total charges and net P&L.

**Charge components per fill:** brokerage, STT or CTT, exchange transaction charges, SEBI turnover fee, stamp duty (buy side only), and GST at 18% on brokerage, exchange charges and the SEBI fee.

**Rates**

- Kept in a dated file, `charges/dhan.toml`, with one block per segment: equity delivery, equity intraday, index futures, index options.
- The first version is filled in from Dhan’s published pricing and the current STT schedule; each block records its source link and effective date.
- A fill uses the block in force on its trade date, so a rate change never rewrites past P&L.
- Options STT and transaction charges apply to premium; futures to contract value.

**P&L**

- Position P&L uses weighted average price, as brokers show it.
- Realised P&L books on each closing fill; unrealised uses the last price.
- Net P&L = gross − charges, shown per position and as a day total.
- Every fill and its charge breakdown is stored, so the Phase 2 tax ledger can rebuild FIFO lots from the same records.

**Acceptance:** unit tests check the charge breakdown for one fill in each segment against a hand calculation, and net P&L for 10 sample trades.

## Desktop app and watchlists

The app has one fixed layout in the MVP: watchlists on the left, the chart in the middle, orders and positions along the bottom, and a toolbar on top.

**Layout**

- **Toolbar:** broker login status (Nuvama, Dhan), mode (Paper, Dhan sandbox, Replay), kill switch, one-click toggle, settings.
- **Watchlists:** tabs of named lists, up to 50 symbols each; rows show symbol, last price, change and % change, updating live.
- **Chart:** the symbol selected in the watchlist (Chart and Chart trading sections).
- **Bottom panel:** tabs for open orders, positions with net P&L, and today’s trades.

**Watchlists**

- Create, rename, delete and reorder lists; add symbols from search, remove with Delete, drag to reorder.
- Stored by the engine, so they survive a reinstall of the app.
- A first-run list holds the NIFTY 50 stocks and the current NIFTY and BANKNIFTY futures.

**Settings:** default quantity per symbol (F&O in lots), SL limit offset in ticks, risk limits, one-click trading, engine address.

**Engine connection:** the app connects to `127.0.0.1` by default; if the engine is down it shows “Engine not running” with a Start button that launches the bundled engine.

**Acceptance:** unit tests cover watchlist storage and the 50-symbol cap; the app starts, connects to a local engine and renders the default layout on all three OSes in CI.

## Broker login and secrets

You log in to each broker once each morning in your own browser; the engine catches the redirect, stores the session token in the OS keychain, and never sees your password or TOTP.

**Guided login**

1. The toolbar shows each broker as Logged in, Expired or Not set up.
2. Clicking Log in opens the broker’s login page in the default browser, with the engine’s local callback (`http://127.0.0.1:<port>/callback/<broker>`) as the redirect.
3. You enter your user id, password and TOTP on the broker’s own page.
4. The engine receives the request id or token, completes the broker’s session calls (Nuvama: vendor session, then session for the request id), and stores the result.
5. The toolbar turns green; data and orders start.

**Dhan sandbox:** the sandbox client id and access token are pasted once into settings and kept until they expire.

**Secrets**

- API keys, API secrets and session tokens live in the OS keychain (macOS Keychain, Windows Credential Manager, Linux Secret Service) under the service name `prism`.
- Nothing secret is written to config files, logs or SQLite; logs redact tokens.
- The app talks to the engine with a random local API key, created on first run and kept in the keychain.
- If the keychain is unavailable (for example a Linux session without Secret Service), the engine refuses to store secrets and says so.

**Expiry:** a 401 from a broker marks it Expired, stops new orders to it, and prompts you to log in again.

**Acceptance:** unit tests cover callback parsing for each broker, token redaction in logs, and the Expired transition on 401.

## Engine API

The engine listens on `127.0.0.1` only, takes the local API key in an `x-api-key` header, and keeps OpenAlgo's request shapes for order endpoints so webhooks can use them in Phase 2.

**REST**

| Method | Path | Does |
| --- | --- | --- |
| GET | `/health` | Engine, feed and broker status |
| POST | `/api/v1/placeorder` | Place an order (OpenAlgo body) |
| POST | `/api/v1/modifyorder` | Change price, trigger or quantity |
| POST | `/api/v1/cancelorder` | Cancel one order |
| GET | `/api/v1/orderbook` | Today's orders |
| GET | `/api/v1/tradebook` | Today's fills with charges |
| GET | `/api/v1/positionbook` | Positions with gross, charges and net P&L |
| GET | `/api/v1/history` | Candles for instrument, timeframe and range |
| GET | `/api/v1/search` | Symbol search |
| GET, PUT | `/api/v1/watchlists` | Read and save watchlists |
| GET, PUT | `/api/v1/settings` | Risk limits and trading settings |
| POST | `/api/v1/killswitch` | Turn the kill switch on or off |
| POST | `/api/v1/replay` | Start, pause, set speed, stop |
| GET | `/callback/{broker}` | Login redirect target |

**WebSocket** at `/ws`: the client subscribes to instruments and receives `tick`, `candle` (each finished 1m), `order` (every order update), `position`, `risk` (limit breach or kill switch change) and `status` (feed and broker health) messages, all JSON with a `type` field.

**Errors:** every error returns `{"status":"error","code":"…","message":"…"}` with codes such as `risk_limit`, `kill_switch`, `broker_rejected`, `broker_expired`, `unknown_symbol`.

**Acceptance:** unit tests cover request parsing, the API key check and the error codes for each endpoint.

## Testing and release

Every crate ships with unit tests that run in CI on each push, and each version tag builds installers for Windows, macOS and Linux on GitHub Releases.

**Testing**

- Unit tests only, per the decision log; each spec section lists its acceptance tests.
- Broker adapters are tested against recorded JSON responses saved under `testdata/`, never against live APIs in CI.
- CI runs `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` for the workspace, and builds the app on all three OSes.
- Before each release, a manual checklist run on a trading day: log in, chart live, place and drag each order type on paper and in the Dhan sandbox.

**Release**

- A `v*` tag builds the engine and app together: `.dmg` for macOS, `.msi` for Windows, AppImage for Linux.
- The app bundles the engine and starts it on launch.
- Installers are unsigned in the MVP, so macOS and Windows show a warning on first open; the README says how to allow it.
- Each release lists its changes and the OpenAlgo commit its broker mappings come from.

## Out of scope and risks

**Not in the MVP:** live orders, the VPS and static IP, Kite, Nuvama orders, Dhan data, market depth, option chain, multiple charts, drawing tools, strategies, backtesting, webhooks, alerts, the tax ledger, partial fills, signed installers, and the DuckDB candle store (added with backtesting in Phase 2, or once candles pass about 50 million rows).

**Risks**

| Risk | Effect | Mitigation |
| --- | --- | --- |
| Nuvama’s charts endpoint is unofficial and may change | No new history | Stored candles keep working; the picker can switch the data broker to Dhan in Phase 2 |
| Nuvama API Connect is free only for a first year | Data cost appears later | Same picker switch; check the plan’s end date in the API Connect dashboard |
| GPUI is still 0.x | Breaking upgrades | Pin GPUI Kit to 1.x and commit `Cargo.lock` |
| Unit tests alone miss UI and timing bugs in chart trading | Wrong order on the chart | The manual pre-release checklist; paper and sandbox only in the MVP |
| Charge rates change (STT, exchange fees) | Net P&L drifts | Dated rate blocks with source links, reviewed each release |
| Unsigned installers | OS warnings scare users | README steps; signing in Phase 2 |

The work is broken into 36 tickets: Tickets

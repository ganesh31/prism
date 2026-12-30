# Prism MVP spec

Dec 19, 2026 · @Ganesh

## Overview

Prism MVP is a desktop app for NSE equity and index F&O where you trade from the chart, with live Nuvama data and orders sent to a paper broker or the Dhan sandbox. No real money moves in the MVP. It is AGPL-3.0, built in Rust with GPUI Kit, and runs on Windows, macOS and Linux.

**Goals**

- Trade from a GPU-drawn chart: click a price to order, drag the order line to modify, cancel from the line.
- Use real market data with no real money at risk.
- Show realised and unrealised P&L, before the broker's charges.
- Ship installers for all three operating systems.

**Done when**

- [ ] On a trading day, logging in to Nuvama and the Dhan sandbox takes under 2 minutes and live ticks move the chart.
- [ ] Limit, SL, SL-M and market orders placed from the chart work on paper and in the Dhan sandbox: each open order shows as a line, moves when dragged, and clears when filled or cancelled.
- [ ] Realised and unrealised P&L match a hand calculation for 10 sample trades.
- [ ] After market hours, a past session replays and paper chart trading works on it.
- [ ] Tagging a release builds installers for Windows, macOS and Linux.

## Decision log

All MVP decisions were settled in the grill session on 19 Dec 2026, the M1 foundations decisions in a second session the same day, and the broker session and order book decisions on 20 Dec 2026; changing one means updating the matching spec below. Hard-to-reverse decisions also have an ADR in `docs/adr/`.

| Area | Decision |
| --- | --- |
| Market data | Nuvama: live ticks over its TCP feed, history from its charts endpoint |
| History fallback | If the charts endpoint fails, use stored candles plus live ticks and show a warning |
| History depth | First open of a symbol fetches 60 days of 1m and 5 years of daily candles. Everything is stored in SQLite; candles sit behind a CandleStore trait so a DuckDB store can replace it in Phase 2, with backtesting |
| Orders | Paper broker and Dhan sandbox only; no live orders in the MVP. Brokers are plugins; one active broker at a time, with paper as a mode (ADR-0005) |
| Hosting | Engine and app both on the laptop; VPS arrives with live trading |
| Instruments | NSE equity, plus NIFTY and BANKNIFTY futures and options |
| Symbols | One master joining Nuvama and Dhan contract files on the exchange token, in OpenAlgo's symbol format, refreshed after 08:00 IST daily |
| After hours | Replay mode: a past session at a chosen speed, with paper chart trading |
| Timeframes | Any number of minutes built from 1m candles, plus daily |
| Indicators | Volume, SMA, EMA, VWAP, RSI, MACD |
| Chart order types | Limit, SL, SL-M, and market from a chart button |
| Click flow | Mini ticket by default; one-click trading is a setting, off by default |
| Default quantity | Set per symbol; F&O in lots; editable in the mini ticket |
| Paper fills | A limit fills only when price trades through it |
| Paper MIS | Squared off at 15:15 as in OpenAlgo's sandbox (25 Dec 2026); this replaced "closing nothing automatically" |
| Paper expiry | Settled when the contract stops trading, at its last price, as in OpenAlgo's sandbox (25 Dec 2026) |
| P&L | Gross only; Prism calculates no charges, the broker handles them (25 Dec 2026). This replaced net P&L after Dhan's charges |
| Risk limits | Max order value (a separate one for futures), max quantity. The daily loss limit moved to Phase 2 (25 Dec 2026) |
| Kill switch | By hand only; blocks new orders and modifies; open orders and positions stay. Its automatic trigger, exits while it is on and the 09:00 reset moved to Phase 2 (25 Dec 2026) |
| Login | Guided manual login each morning; no stored TOTP secrets |
| Secrets | OS keychain |
| Watchlists | Multiple named lists, up to 50 symbols each |
| App layout | A workspace of widgets that can be moved, popped out and customized, under one fixed bar (25 Dec 2026, ADR-0006). This replaced one fixed layout |
| Start screen | Each time the app opens you choose where orders go, paper trading or an order broker, and the app then shows only that; changing it means going back there (26 Dec 2026). It replaced a list of brokers and a mode menu in the bar, which made one choice look like several |
| The bar | Shows the choice, whether there are live prices, and holds the kill switch; logs in to Nuvama too (26 Dec 2026) |
| Charts on screen | Many (25 Dec 2026). A watchlist drives the active chart, the one last clicked, as in OpenAlgo (30 Dec 2026). This replaced link colours, which had to be set by hand for each new widget |
| Order pad | One in the whole app, as in OpenAlgo (25 Dec 2026) |
| Operating systems | Windows, macOS, Linux |
| Testing | Unit tests |
| Release | GitHub Releases installers built by CI on each tag |
| Name | Prism |
| Dhan adapter | Sandbox URL only; the code holds no live Dhan URL and no live/sandbox switch until Phase 2 (ADR-0003) |
| Kite | Crate removed for the MVP; it returns as `prism-broker-kite` in Phase 2 |
| Order book | The broker's order book is the record; Prism keeps none of its own and names orders by `(broker, orderid)` (ADR-0004, superseding ADR-0001) |
| Order tag | A UUIDv7 sent to the broker with each order (Dhan `correlationId`); the broker holds it and the engine never stores it, so a retry never places a second order |
| Active broker | One broker logged in for orders at a time; changing broker is logging in to another; Nuvama stays the data source in the MVP (ADR-0005) |
| Session isolation | Broker sessions share no secrets, HTTP state, callbacks, loss limits or P&L (ADR-0005) |
| Symbol names | OpenAlgo's common format; indices `NIFTY` and `BANKNIFTY` on `NSE_INDEX`, data only; Dhan's lot and tick size win when the files disagree |
| Login callback | `/<broker>/callback` as in OpenAlgo, accepted only against a one-time pending login (10 min); Nuvama sends no `state` |
| Market calendar | `calendar/nse.toml` of holidays and special sessions, seeded from OpenAlgo's 2026 data and reviewed each release |
| Ticks | Kept in memory only; candles are stored, and replay plays stored 1m candles |
| Replay | The chart's symbol against its own fresh paper broker, in forced paper mode; live candles keep recording |
| Parked for Phase 2 | A merged order book across brokers; several accounts or one window per broker |
| Storage library | `prism-store` crate on rusqlite with bundled SQLite and rusqlite_migration (ADR-0002) |
| Config | No config file: settings live in SQLite; the engine takes only `--port` (default 5005) and `--data-dir`, plus the hidden flags `--with-app`, `--watch` and `--record-dir` |
| Keychain scope | The keychain is the laptop's own; a headless VPS needs another secret store in Phase 2 (ADR-0003) |

## Architecture

The engine and the app both run on your laptop: the data broker feeds prices through one feed bus, and every order passes the OMS risk checks before it reaches the active broker or, in paper mode, the paper broker. A replay plays into a feed bus of its own and its orders go to a paper broker of its own, so neither mixes with the live ones.

```
                    ┌──────────────── Engine (laptop, 127.0.0.1) ────────────────┐
 Data broker  ───▶  │ Data plugin ──▶ Feed bus ──▶ History store (SQLite,         │
 (Nuvama, MVP)      │ (ticks+history)   ▲  │       CandleStore trait)            │
                    │                   │  ▼             │                       │   REST + WebSocket
                    │              Replay ◀──────────────┘                       │ ◀──────────────▶  Desktop app (GPUI Kit)
                    │                                                            │                   chart + chart trading,
 Active broker ◀──  │ Order plugin ◀── OMS + risk (limits, kill switch)          │                   watchlists, positions,
 (Dhan sandbox)     │                     │                                      │                   guided broker login
                    │ Paper broker ◀──────┘        Active broker + paper mode    │
                    └────────────────────────────────────────────────────────────┘
```

In the MVP Nuvama supplies data in every mode, and orders go to the active broker (the Dhan sandbox) or, in paper mode, to the paper broker. In Phase 2 the active broker supplies its own data too.

## Broker plugins and active broker

Every broker is a plugin that declares what it can do. Prism is logged in to one active broker at a time, as OpenAlgo is, and paper trading is a mode rather than a broker you switch to (ADR-0005).

**Capabilities** a plugin declares: `live_data`, `history`, `orders`, `sandbox`, `order_updates`. The engine only offers a broker for what it supports.

**Active broker and paper mode**

- The **active broker** is the one broker logged in for orders; its order book, positions and trades are what Prism shows. Changing broker means logging in to another one, which logs the old one out and stops its feed.
- Before that login, if orders are open at the current broker, the app warns that they keep running there but leave Prism's view, and asks you to confirm. The engine enforces it: without `confirm`, such a switch is refused with `open_orders` and their number, and so is one whose current order book cannot be read or that has an order still waiting for the broker's answer (the number is then `null`). With `confirm` the book is not read, and an order still waiting for the broker's answer holds the switch up for 5 s at most, so a broker that is down can always be left. New orders, modifies and cancels wait while a switch is made: 10 s at most, then they are refused with `broker_unavailable` and nothing is sent. If the new broker's session ends meanwhile, it is saved and orders go to paper until you log in.
- **Paper mode** sends orders to the paper broker instead, and Prism then shows paper's books. With no active broker, Prism is in paper mode.
- In the MVP Nuvama is the data source in every mode, because the Dhan sandbox has no market data and Nuvama may not take orders. In Phase 2 the active broker supplies its own data.
- You make the choice on the app's start screen, each time the app opens (Desktop app and watchlists); it offers paper mode as Paper trading.
- The choice is saved as the `broker` settings row (active broker id, paper mode). A saved broker that is logged out at startup stays saved; Prism runs in paper mode until you log in.

**Session isolation**: nothing from one broker session is read, written or counted by another (ADR-0005).

- The engine hands each adapter only its own keychain entries; adapters never read the keychain. Live Dhan (Phase 2) gets `dhan.*` names, separate from `dhan_sandbox.*`.
- Each adapter owns its HTTP client, cookie jar and rate-limit state.
- A login callback is accepted only against a one-time pending login for that broker (Broker login and secrets).
- Day P&L is per broker, and so is the daily loss limit in Phase 2.
- Candles carry no source column in the MVP, since only Nuvama supplies them; revisit when Dhan data arrives.

**Plugin shape:** one crate per broker (`prism-broker-<name>`) implementing `MarketData`, `HistorySource` and `ExecutionBroker` as far as it can, plus its own login flow and symbol-file loader for the symbol master.

**Plugin descriptor:** each broker crate exposes a `BrokerPlugin` with an id, a display name, `capabilities()`, `session_status()` and optional constructors for its `MarketData`, `HistorySource` and `ExecutionBroker`.

- `Capabilities` is a plain struct of bools: `live_data`, `history`, `orders`, `sandbox`, `order_updates`. `order_updates` means the broker pushes order updates itself; brokers without it are polled, and every broker still emits `OrderUpdate` events.
- `SessionStatus` is `LoggedIn`, `Expired` or `NotSetUp`. Dhan sandbox is `LoggedIn` when its client id and token are in the keychain and turns `Expired` on a 401; paper is always `LoggedIn`.
- The registry of plugins lives in `prism-broker`: paper and Dhan sandbox in M1, Nuvama from M2.
- The active broker and paper mode live in `prism-oms` (P-37, replacing the M1 slot picker): only a logged-in broker with `orders` can be active, and the choice is saved in the `settings` table.

**MVP coverage**

| Broker | Live data | History | Orders |
| --- | --- | --- | --- |
| Nuvama | MVP | MVP | Phase 2 |
| Dhan | Phase 2 | Phase 2 | MVP (sandbox) |
| Kite | Phase 2 (paid plan) | Phase 2 (paid plan) | Phase 2 |
| Paper | — | — | MVP |

**Acceptance:** unit tests check that only a logged-in broker with orders can be active, that logging in to another broker warns about open orders and then shows only the new broker's books, that paper mode works with the Nuvama feed (a fake data plugin stands in for Nuvama until M2), that a logged-out saved broker stays saved, and that one broker's update or token never reaches another.

## Symbol master

One instruments table maps every NSE equity, the NIFTY and BANKNIFTY indices and their F&O contracts to both brokers, joined on exchange and exchange token. OpenAlgo keeps one master per logged-in broker; Prism joins two, because in the MVP data comes from Nuvama and orders go to Dhan (ADR-0005).

- **Sources:** Nuvama's `instruments.zip` (public, no session needed) and Dhan's `api-scrip-master.csv`.
- **Refresh:** as OpenAlgo does, with an 08:00 IST cutoff, since the exchanges publish the day's list before then: at startup, download if the last download was before the most recent 08:00 IST; while running, download again at 08:00 IST each day.
- **Join:** on exchange plus exchange token. A row found on one side only is kept and flagged `data_only` or `orders_only`; a `data_only` instrument can be charted but not traded. When both files list a contract but disagree on lot size or tick size, Dhan's values win (Dhan takes the orders) and a warning names the contract. When they disagree on which contract it is (one token under two symbols, or one symbol under two tokens), Nuvama's row is kept `data_only`, without Dhan's id, even when one of the rows matches (a contract in such a conflict that only Dhan lists is left out), and a warning names it, so an order can never reach a contract other than the one named. (The December 2026 files have no such conflict.)
- **Symbols:** OpenAlgo's common format: `INFY` on `NSE`, `NIFTY30DEC26FUT` and `NIFTY30DEC2624000CE` on `NFO`, and the indices `NIFTY` and `BANKNIFTY` on `NSE_INDEX` (display names "Nifty 50" and "Nifty Bank"). `NSE_INDEX` instruments are always `data_only`.
- **Fields:** symbol, exchange (`NSE`, `NFO` or `NSE_INDEX`), exchange token, ISIN for equity, display name, instrument type, expiry, strike, option type, lot size, tick size, Nuvama token, Dhan security id, and the `data_only`/`orders_only` flag.
- **Scope:** NSE EQ series; NFO contracts whose underlying is NIFTY or BANKNIFTY; the NIFTY and BANKNIFTY indices.
- **Storage:** SQLite table `instruments`, swapped in one transaction; the old copy stays until the new one has loaded.
- **Expired contracts:** a refresh drops contracts past expiry, so they can't be searched or ordered; their stored candles stay in `candles`. An order for one still gets `not_tradable`, not `unknown_symbol`, after the refresh and after a restart: an NFO symbol in OpenAlgo's format names its expiry, so the check reads it back from the symbol. A paper position in one is settled at expiry (Orders, paper broker and Dhan sandbox).
- **Search:** prefix and fuzzy match on symbol and display name, under 50 ms on the full table, served at `GET /api/v1/search?query=…&exchange=…&limit=…` (limit 20 by default, 100 at most) from P-06 with its Bruno requests. Results come best first: exact symbol, then contracts on that underlying (so `NIFTY` lists the index and NIFTY contracts before NIFTYBEES), then other matches; rows use OpenAlgo's field names (`symbol`, `exchange`, `token`, `instrumenttype`, `expiry` as `29-DEC-26`, `lotsize`, `tick_size`) plus `availability`.
- **Orders:** every new order is checked against the table before any broker sees it: a `data_only` or expired contract gets `not_tradable`, and any other unlisted symbol gets `unknown_symbol`. An unlisted NFO symbol whose own expiry has passed counts as expired, whether or not it was ever listed, since the table keeps no old rows. Paper is checked too.
- **Failure:** if a download fails, keep the last table, try again every 15 minutes, and warn (in the log from P-06; in the app through the `status` message from P-20). On a first run with no table, the engine waits for the first download attempt before serving; if that fails it serves anyway (health, order book), returns empty searches, and refuses every new order with `unknown_symbol` until a retry succeeds. A refresh whose file lacks a whole segment (NSE equity, an index, or the unexpired futures or options of an underlying) counts as failed, so it never replaces the stored table. So does a download over 256 MiB, or a Nuvama CSV that unpacks to more (both files are under 30 MB today): the read stops at that file's limit. The limits are per file: both downloads and the unpacked CSV can be held at once.

**Acceptance:** unit tests join sample files from both brokers; lot size and tick size are correct for five known contracts; a lot-size mismatch takes Dhan's value; an expired contract is rejected; the indices load as `data_only`.

## Nuvama data and history store

A `prism-broker-nuvama` crate implements `MarketData` for live ticks and a `HistorySource` for candles, ported from OpenAlgo's Nuvama plugin (`broker/nuvama`) with credit in NOTICE. Its tests use answers recorded once from a real Nuvama account and redacted, under `testdata/nuvama/`.

**Live ticks**

- Nuvama's feed is a plain TCP socket (`ncst.nuvamawealth.com:9443`) carrying one JSON message per line, not a WebSocket.
- A subscribe replaces the whole symbol set, and requests sent back to back can be dropped, so the engine sends the full set in one batched request whenever it changes, as OpenAlgo does.
- The set is the union of the open charts' symbols, the list each open watchlist shows, and every symbol with an open order or position (so paper fills and P&L keep working). One subscription per symbol, however many views use it. If two wanted instruments share a Nuvama streaming symbol, neither gets live prices, and the log says so. Open orders and positions are read every 15 s from the active broker and paper; if a broker can't be read within 5 s, its last symbols stay subscribed. Until the app sends the chart and watchlist symbols (P-19, P-20), the engine's hidden `--watch EXCHANGE:SYMBOL` flag stands in for them.
- Each tick carries last price, volume, timestamp, the previous close (Nuvama's `c`, as OpenAlgo reads it), and best bid and ask where Nuvama sends them. A quote without a readable time is skipped, since its price could be hours old. Ticks are kept in memory only; nothing stores raw ticks (the hidden `--record-dir` flag, for test data, is the one exception). The engine subscribes to Nuvama's `quote` type, from which OpenAlgo maps no best bid and ask (it takes those from the `quote2` depth type), so ticks have no bid and ask for now. Real quotes do carry them for a stock (`bPr`, `aPr`, seen 24 Dec 2026; zero for an index), so P-41 can add them without `quote2`.
- **First price:** the feed sends nothing for a symbol until its quote changes (30 Dec 2026: 51 stocks subscribed after the close, no quote in 25 s). So when the app subscribes to NSE stocks nobody had, and for every subscribed one after a login, the engine also asks Nuvama's ready-made "Nifty 500" group (`accounts/groups/symbols`, id `-44`) for their prices: 500 stocks in one call of about half a second, however many are wanted. It takes turns with history at 8 requests a second, and after a network error or a rate limit it asks again after 2 s, then 4, 8 and so on up to every 60 s, and at once when a list is opened. Futures, indices and stocks outside the group wait for the feed, so after the close they may show no price. Prism makes no group in your Nuvama account. A price goes to the app as a tick unless a live one at least as new has come. It is only shown: it never reaches the feed bus, so it fills no order, values no position and builds no candle.
- A heartbeat goes out every 30 s. With nothing at all received for 180 s while a subscribed symbol's market is open, the engine reconnects (OpenAlgo's rule plus the market calendar; 30 s of quiet is normal on illiquid symbols). Quiet before the open does not count, to within one heartbeat. Changing the symbol set does not restart the 180 s, as it does in OpenAlgo, unless nothing was subscribed before.
- On disconnect, reconnect with backoff (1, 2, 4 … 30 s, starting over once a quote arrives, not an error) and resubscribe; the app shows "Feed reconnecting" while down.
- The feed disconnects when its session ends, at 03:00 IST (noticed within 30 s) or on a 401 to a Nuvama call made with the current session, and connects again after the next login.

**History**

- First open of a symbol fetches up to 60 days of 1m candles and 5 years of daily candles, paging backwards from newest; each page is written as it arrives, so the chart shows today at once and fills in backwards. Paging stops when Nuvama returns nothing older or answers "No data available" (`ETRD0009`); any other refusal is an error, so the next open asks again. So is an answer without its columns, or with a candle that can't be read: the readable ones are stored, but the page does not count as filled. (OpenAlgo reads every refusal as no data, but remembers none.) Nuvama holds at least the full 60 days of 1m candles (on 23 Dec 2026 it still had 21 Oct). No background prefetch for watchlist symbols.
- Later opens fetch only the gap since the last candle history gave, starting with that candle again in case it was not final. The table `history_coverage` keeps the stretch history has filled in without a hole for each instrument and timeframe, because stored candles alone can't show a gap once ticks build candles too. A gap counts as filled only when its last page joins the rest; a fill cut short carries on at the next open. Nothing is fetched while no new candle can have finished: twice in the same minute, or after the close once it has been read 5 minutes past it.
- Only finished minutes are stored from history; the current one belongs to the candle builder. Today's daily candle is stored as it stands and fetched again until the close.
- Nuvama stamps each 1m bar with its close time; the plugin converts it to the bar's start time. A daily candle is stamped 00:00 UTC of its IST date, as in OpenAlgo. Two bars with the same 1m stamp (Nuvama splits some minutes, often the last) are merged into one candle. Bars before the session open (the pre-open match Nuvama reports on special sessions) are dropped. Both differ from OpenAlgo, which keeps the first of the two and folds pre-open bars into the first candle: against the daily candles recorded on 23 Dec 2026, only this way gives the right close and range.
- `HistorySource::fetch_candles(instrument, timeframe, from, to)` is one bounded request that answers its newest part and where the next older page begins; `Timeframe` is `Minute1` or `Day1`, and `Candle` (in `prism-core`) has `Decimal` OHLC, `u64` volume and a bar-start time in UTC. Paging, pacing (8 requests a second, as in OpenAlgo) and 429 back-off (1, 2, 4, 8 s, then give up) live once in the history service, not in each plugin.
- Candles are written through the CandleStore trait into SQLite table `candles` (instrument, timeframe `1m` or `1D`, time, OHLCV), primary key on the first three; a re-fetch overwrites the same rows, so for finished minutes a history candle replaces one built from ticks.
- Served at `GET /api/v1/history` from P-09, with its Bruno requests: `symbol`, `exchange`, `interval` (`1m` or `D`; any `Nm` or `Nh` from P-11), and optional `start_date` and `end_date` (IST, both included), in OpenAlgo's names. It answers once the newest page is in, or after 5 s, with `filling: true` while older pages are still arriving, and `warning` set to the fallback text below when Nuvama could not be read. A contract no longer in the symbol master is served from the store.

**Fallback:** if the charts endpoint errors or returns nothing, the chart uses stored candles plus live ticks and shows "History unavailable, showing stored data". Nothing blocks.

**Acceptance:** unit tests decode recorded tick and candle payloads; bar-close times become bar starts; gap fill adds no duplicates; a history candle replaces a tick-built one; a failed history call leaves stored candles readable.

## Feed bus, candles and replay

Every tick flows through a feed bus, so the chart, the paper broker and the risk checks see the same prices. Live ticks have one bus; a replay has another of its own, so the two never mix.

**Feed bus**

- A tokio broadcast channel of ticks, plus a latest-price map per instrument.
- Consumers: candle builder, paper broker, risk checks, the app's WebSocket.
- A slow consumer drops old ticks rather than blocking the feed, and logs how many it dropped.
- The latest price values MARKET and SL-M orders for the order-value limit, on new orders and modifies; it counts only if under 60 s old during a session (or under 60 s ahead, for clocks that differ), and at any age outside one (no ticks are expected then). Without one, such orders are still refused; an SL-M's trigger price never stands in for it. It only values them: paper fills them at a later tick. The market calendar says when the order's segment is in session, so an F&O price goes stale until 15:45, not 15:30.
- The bus lives in `prism-feed`; the OMS asks it for prices through a `LastPrice` trait, so the OMS needs no feed of its own.

**Market calendar**

- `calendar/nse.toml` lists each year's trading holidays and special sessions (Muhurat, weekend budget sessions) with their session times and source links, plus dated normal session times. The first data is ported from OpenAlgo's seeded 2026 holidays (credit in NOTICE) and checked against NSE's circulars; it is reviewed each release, and each new year is added from NSE's circular when it is published (usually mid-December).
- It answers, for a segment, whether an IST date is a trading day and what its session times are. Segments: cash (NSE equity and the `NSE_INDEX` indices) runs 09:15 to 15:30 IST; F&O (`NFO`) runs 09:15 to 15:45 IST since 7 December 2026 (15:40 from 3 August 2026, 15:30 before). The stall check, candle alignment, the replay session list and "is the market open" all ask it.
- A date in a year the file does not cover is unknown, never guessed. Callers that must go on assume a normal weekday with the latest session times and log that the year's holidays are not known.
- An index future or option stops at 15:30 on its own expiry day (OpenAlgo applies this per contract); the calendar does not model it, so the last few F&O candles of an index expiry day may be empty. Paper's expiry settlement does apply it.

**Candle builder**

- Builds 1m candles from ticks, aligned to IST minutes from the session open; writes each finished candle to the history store. It builds only the current minute and gaps history has not covered; history wins for finished minutes, so a tick-built candle is stored only where none is. A minute is finished by the first tick of a later one, or 5 s after it ends; a tick for a finished minute builds nothing. A finished candle that can't be written is kept, shown and tried again every second. Ticks carry the day's running volume, so a minute's volume is how far it moved. The first quote after subscribing repeats the last trade: if it is an instrument's first of the day and from a minute already over, it only sets the volume to count from.
- After a break in the feed, the first minute back takes the volume of the break, and the minutes missed have no candle; history corrects both at the next open.
- Known limit: Nuvama's own 1m bars start about 26 s before the minute they are stamped with (measured against live INFY and NIFTY ticks over 41 minutes on 24 Dec 2026; not checked on other days), while ticks carry the exchange's times. So a finished minute's prices and volume can change a little when history replaces it. History still wins, because it also fills the minutes a feed break leaves out and corrects the first minute back, which takes the break's whole volume.
- Known limit: Nuvama leaves out some minutes, and a tick-built candle for one stays, because deleting it could lose real trades. If Nuvama counted those trades in the minute beside it, their volume is there twice. Its closing minute was missing on 1 of 43 stored INFY days.
- Any N-minute timeframe, N from 1 to one full session (375 for cash, 390 for F&O), is built from stored 1m candles on request, aligned to the session open (so 75m gives 09:15 to 10:30); a short last bar is kept as it is (60m on cash ends with 15:15 to 15:30). `GET /api/v1/history` takes `Nm` or `Nh` for these, and includes the candle still forming.
- Daily candles come from Nuvama's daily history; today's daily candle updates from ticks until the close, after which history's official close stands. Without history, today's is built from its 1m candles, or, if history was read earlier in the day, extended with the ones that ended since (`history_coverage` keeps when it was read). The minute still being built counts as being as new as its last tick, and the volume since is added only while no tick has given the day's whole volume.

**Replay mode**

- Available any time; the default when the market is closed.
- Replays the chart's symbol only (one symbol at a time, however many charts are open), on any IST day with stored 1m candles for it.
- Play at 1×, 5×, 20× or 60×, pause, or step one candle. A step pauses, and plays to the next close: the rest of a candle already begun, else a whole one. After the last candle the replay stays, finished, until it is stopped or another starts.
- Each 1m candle becomes four ticks: open, low, high, close for a rising candle (close ≥ open), open, high, low, close for a falling one, with the volume on the close tick. At 1× they come 15 s apart.
- Replay uses its own fresh paper broker, flat at the start of each session and discarded at the end, so replayed fills never touch today's paper positions or P&L. It forces paper mode, so the active broker can't be reached, and the app shows a REPLAY banner. A replay starts once every order, modify and cancel under way has its broker's answer; if one takes longer than 5 seconds the start is refused with `broker_unavailable`. While replay runs, the chart and that paper broker see replayed ticks; the live feed keeps recording candles in the background.
- The replay's paper broker is named `replay` in order rows, so a modify or cancel meant for it or for paper never reaches the other. Only the replayed instrument can be ordered. The kill switch and the risk limits hold, with MARKET and SL-M orders valued at the replayed price, which is gone when the replay stops. A contract that has expired since can be traded in its replay; an index still can't.
- Open orders at the active broker, or in paper, keep running out of view while a replay runs, so the app warns before starting one, as before a switch (P-33). A broker switch made meanwhile takes effect when it stops.
- While an instrument is replayed, `GET /api/v1/history` for it ends at the minute being played, so the chart can't show what is still to come. Its default range counts back from the day played.
- The replay's paper broker follows paper's rules by the replayed time, square-off and expiry included, and saves nothing. A step answers once its ticks' fills are in the book. When the last candle has played, the session is closed: open orders are cancelled and new ones refused.
- Served at `/api/v1/replay`: `POST` with an `action` of `start` (`symbol`, `exchange`, and optional `date` and `speed`; the newest stored session and 1× if left out), `play`, `pause`, `step`, `speed` or `stop`; `GET` for how it stands, and with `symbol` and `exchange` also the days that can be replayed and whether the market is open. A day can be replayed if the calendar has a session on it and it has stored 1m candles.

**Acceptance:** unit tests build 1m, 3m and 75m candles from a recorded tick file; a 60m day ends with a short bar; replay of a known session reproduces its stored candles; a replayed limit order fills on the right candle; a replayed fill leaves the live paper broker untouched; the calendar knows a 2026 holiday and a special session.

## Chart

A chart widget, drawn on a GPUI canvas, holds one symbol’s price, volume and up to two indicator panes, and stays smooth at 60 fps while ticks arrive.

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

**Mini ticket:** with one-click off (the default), each click opens a small ticket at the cursor (one in the whole app; a click on another chart moves it there), pre-filled with side, type, price and the symbol’s default quantity. Enter sends, Esc closes. With one-click on, the order goes at once; the setting shows a warning the first time it is turned on.

**What is drawn**

- Open orders: a line per order, labelled side, type, quantity and price; buy in one colour, sell in another; pending changes shown dashed until the broker confirms.
- Position: a line at the average price with quantity and live P&L.
- Fills: an arrow on the candle where each fill happened.

**Rules**

- Prices snap to the instrument’s tick size; F&O quantities are whole lots.
- Every action goes through the engine’s risk checks; a rejection shows as a toast with the reason and the line returns to where it was.
- A drag that the broker rejects snaps the line back.
- Lines update from the engine’s order-update stream, not from the click, so the chart always shows the broker’s state.

**Acceptance:** unit tests cover click-to-side rules, tick snapping, lot rounding and drag-to-modify maths; a scripted paper session places, drags and cancels each order type.

## Orders, paper broker and Dhan sandbox

Orders follow one lifecycle whichever broker gets them. The broker's order book is the record (ADR-0004): the engine reads it and pushes every change to the app as it happens.

**Order lifecycle:** `pending` (sent, not yet acknowledged) → `open` → `complete`, `cancelled` or `rejected`. An SL or SL-M sits in `open` with a trigger until price reaches it. A modify keeps the same order id.

**Broker trait changes**

- Add `modify_order(id, price, trigger_price, quantity)` to `ExecutionBroker`.
- Add an order-update stream: each broker emits `OrderUpdate` events (status, filled quantity, average price, reason).
- Orders are named `(broker, orderid)` with the broker's own order id, as OpenAlgo returns it; every order row and every modify or cancel carries `broker`, and a request for a broker that is not active (or paper, in paper mode) is refused.
- Each new order gets a UUIDv7 **order tag**, sent where the broker takes one (Dhan `correlationId`); the engine never stores it, the broker holds it on the order. After a network error the adapter looks the order up by its tag before retrying, so a retry never places a second order. Paper, being a broker, keeps the tag on its own order (a `tag` column on `paper_orders`), so its dedupe survives a restart.
- If a place request fails and the tag lookup cannot say whether the order exists, `placeorder` answers `"status": "unknown"` with the tag and does not retry; the next poll shows the order if it was placed.
- `orderbook`, `positionbook` and `tradebook` read the active broker's books (paper's in paper mode). Orders placed outside Prism appear like any other and can be modified and cancelled.
- `ExecutionBroker::order_updates()` returns a broadcast receiver of `OrderUpdate { broker_order_id, status, filled_quantity, average_price, reason, time }`. For polled brokers the engine keeps the last poll of the book in memory only, to turn polls into updates; it is never saved and is fetched again after a restart.
- An update is applied only to an order of the broker that sent it.

**Paper broker**

The rules for what closes by itself are ported from OpenAlgo's sandbox (`sandbox/squareoff_manager.py`, `position_manager.py`, `catch_up_processor.py`, `order_manager.py` and `services/contract_session.py`). The fill rules are Prism's own and stricter: OpenAlgo fills a limit when price only touches it, and a market order at once from a quote.

*Fills*

- Orders rest on a book until prices from the feed bus reach them. Only ticks published after an order was placed, or last modified, count for it, and only trades from inside the session: a pre-open print, a tick stamped at or after the close, or an old trade repeated on subscribing (over 60 s before the order was placed, last modified or loaded at a restart) fills nothing.
- Buy limit fills when a trade prints below the limit; sell limit when one prints above it. Fill price is the limit.
- SL triggers when price trades at or through the trigger, then behaves as a limit from the next tick; SL-M triggers the same way and fills at the next tick's last price. A triggered order stays triggered, also across a restart.
- Market orders fill at the next tick's last price.
- F&O and equity follow the same rules; no partial fills in the MVP. IOC is refused.
- A price crossed while the engine was off fills nothing: orders carry on from the next tick.

*Changing and refusing orders*

- An open order can be modified or cancelled and keeps its id. A modify may only set a price the order type has, and not the trigger of an order already triggered. Whichever of a fill, a modify and a cancel comes first wins; the others see the order as it then stands.
- A new order carrying the tag of an order paper holds gets that order back, before any other check, the kill switch included, since nothing new is placed.
- From the instrument's session close until 09:00 on its next trading day, new orders are refused with `market_closed`, whose message points to replay. From 09:00 they wait for the open.
- From the square-off time to the close, an MIS order is accepted only if it reduces an open MIS position.
- Cash equity takes CNC and MIS, F&O takes NRML and MIS, as in OpenAlgo; any other pair is refused.
- A CNC sell for more than the CNC shares held, less those in open CNC sells, is refused.

*What closes by itself*

- **Orders:** every order still open at its instrument's session close is cancelled, as all are DAY orders.
- **MIS square-off:** at 15:15 IST, for cash and F&O, open MIS orders are cancelled, then each MIS position is closed by a market order. In a session that does not include 15:15 (an evening Muhurat), it is 15 minutes before the close. If no tick fills a closing order by the close, it fills at the last price seen.
- **Expiry:** when a contract stops trading on its expiry day (15:30 for an index contract, even while F&O runs to 15:45), its open orders are cancelled and its position is settled at its last price. If none was ever seen, an option settles at zero and a future at its average price.
- **Missed while the engine was off:** done at the next start, at the last price saved with the position, or the average price if there is none. If the session is still running, a missed square-off uses the next tick instead. Its P&L belongs to the day it was due, never to today.
- These run inside the paper broker, so the kill switch and risk limits never stop them. Each shows in the order book as an order, with the strategy `AUTO_SQUARE_OFF` or `EXPIRY_SETTLEMENT`, and can't be modified or cancelled; one missed while the engine was off shows in the book of the day it was done, with the day it was due as its reason. What happens at a close runs 5 s after it, so the session's last ticks count.
- CNC and NRML positions carry overnight. CNC stays a position: there are no holdings or T+1 settlement in the MVP. A delisted share stays open at its last price, since the exchange sets no price to close it at.

*Storage*

- Orders and positions are saved in SQLite (`paper_orders`, `paper_positions`), an order's fill and its position in one transaction, before the update goes out. A position's last price is saved at least every 30 s while it changes, and at shutdown.
- The paper day starts at 09:00 IST: the order book shows only that day's orders, and realised P&L starts again from zero. Older rows are kept, so a tag still finds its order.

**Dhan sandbox**

- The adapter only knows the sandbox URL (`https://sandbox.dhan.co`) and uses sandbox credentials; no live URL exists in the code (ADR-0003). Its request mapping matches live Dhan, so Phase 2 adds a URL, not a new adapter.
- Order updates by polling the order book every 2 s if the sandbox has no push feed, plus once after login and at startup.
- Symbols map through the symbol master’s Dhan security id.

**Acceptance:** unit tests cover every lifecycle transition, trade-through fills, SL triggers, modify keeping the id, a fill and a cancel racing, square-off on a normal day and in an evening session, expiry settlement at 15:30, both after days with the engine off, restart recovery, Dhan payload mapping for all four order types, a retry after a network error finding the order by its tag, the `unknown` answer, and an order placed outside Prism showing in the book.

## Risk limits and kill switch

The order limits are checked on every new order and every modify, before anything reaches a broker. OpenAlgo has no account-wide limits; where one of its features has the same rule, Prism follows it (25 Dec 2026).

| Limit | Default | Checked on | Value used |
| --- | --- | --- | --- |
| Max order value | ₹2,00,000 | New order, modify, except futures | Quantity × limit price; for market and SL-M, quantity × last price |
| Max futures order value | ₹20,00,000 | New order, modify, futures only | The same; one NIFTY lot is worth ₹15,60,000 at 24,000 |
| Max quantity | 5,000 shares or 20 lots | New order, modify | Order quantity; F&O in lots |

- Limits are set in the app’s settings and stored by the engine; changing one while the kill switch is on does not turn it off.
- **Whole lots:** an F&O quantity that is not a multiple of the lot size is refused with `invalid_request`, as in OpenAlgo's sandbox. A contract the symbol master does not list (traded in a replay, or placed outside Prism and modified in it) has no known lot size: 5,000 units is its quantity limit.
- An order over a limit returns the limit's name, the value and the cap (`limit`, `value` and `cap` beside `code`), shown in the app’s toast.
- Market and SL-M orders with no known last price are rejected.

**Kill switch**

- Turned on by one click in the app’s bar, or with Cmd-Shift-K on macOS and Ctrl-Shift-K elsewhere from any Prism window, without a question. Turned off only by the button in the bar, after a confirmation.
- **A newer halt wins:** the engine counts how often the switch was turned on (`halts`). The app names the time it showed when it turns the switch off, and the engine refuses with `halted_again` if it was turned on again since, whichever request arrives first. Without the number, `halt: false` always turns it off.
- Covers the active broker and paper.
- While on: new orders and modifies are rejected, also an order that would close a position; cancels still go through. To close a position, turn the switch off first.
- Open orders and positions are left as they are.
- Stays on until turned off by hand or the engine restarts.
- Shown as a red strip in every window of the app. If it was on when the connection to the engine was lost and is off when it returns, the app says so.

**Phase 2, before live orders** (moved out of the MVP on 25 Dec 2026)

- **Daily loss limit:** a day's loss at one broker (default ₹5,000) turns the kill switch on. It counts today's realised P&L plus all unrealised P&L from the average price, as in OpenAlgo, and never a replay's. It was built in P-15 and taken out before merging; commit 26c8409 in pull request #44 has it, with its tests.
- **The switch it needs (P-16):** exits go through while the switch is on and skip the order limits, or a loss would block the orders that close the losing position; the switch says why and when it turned on; it survives a restart; it resets at 09:00 on a trading day, after reading the positions again, so yesterday's loss cannot turn it back on.

**Acceptance:** unit tests cover each limit at, below and above its cap; a part lot is refused; cancels pass while the switch is on.

## P&L

Prism shows gross P&L and calculates no charges: the broker works out its own brokerage and taxes and bills them on the contract note (25 Dec 2026). Paper results are therefore before costs, and the app labels P&L as before charges.

- Position P&L uses weighted average price, as brokers show it.
- Realised P&L books on each closing fill and is today's only. Unrealised P&L counts from the average price at the last price, also for a position held overnight.
- The last price is the feed's, however old: only orders need a fresh one. When the feed has none, paper's saved last price counts. A replay's positions are valued at the replayed price.
- P&L is shown per position and as a day total, per broker, rounded to the paisa.
- A position with no price yet shows no P&L, never 0. The day total then counts only what it realised, and says it is not complete.
- **Phase 2, before live orders:** every fill is stored in SQLite, with its broker, so the tax ledger can rebuild FIFO lots. A broker's trade book only covers today. Paper and sandbox trades are not taxed, so the MVP stores none (moved on 25 Dec 2026).

**Acceptance:** unit tests check realised and unrealised P&L and the day total for 10 sample trades against a hand calculation.

## Desktop app and watchlists

The app is a workspace of widgets: every part of the screen except one thin bar is a widget you can move, resize, close, add again and pop out into its own window (ADR-0006).

**The start screen** opens in the main window each time the app starts, and asks where orders go: **Paper trading**, or an order broker (the Dhan sandbox in the MVP). What you choose is what every widget shows until you choose again.

- **Your last choice** is marked, and none is preselected. The engine keeps the choice, and an order you left open keeps running while the start screen is shown.
- **A session that is still valid is reused**, so choosing is one click. An order broker that is Expired or Not set up can't be chosen, and the screen says why and what to do. The Dhan sandbox has no login page: its stored token is its login, until P-42.
- **Then live prices:** if Nuvama is not logged in, the next step offers its login, or **Continue without live prices**. Stored charts still open then, but paper refuses orders without a fresh price. The step goes away by itself once the login is done.
- **Open orders:** the app asks first only if the engine refuses the change with `open_orders`; it gives their number, or says they can't be counted.
- **Only what the engine says:** you go in when the engine reports the choice, not on the click. While it isn't connected nothing can be chosen, and the bar above says how it stands, with Start. If the app can't read what the engine says, because one is older than the other, the screen says so. If the engine makes the choice but can't save it, you go in and are told that it counts until the engine stops.
- **Pop-out windows** saved in the layout open once you have chosen.
- **Switch** in the bar comes back here. Until you choose something else nothing changes, and **Back** returns to the workspace; it waits while a choice is being made, as leaving would not stop it. Pop-out windows stay open, and the step for live prices is left out: the bar has it.

**The bar** stays at the top of the main window, so what it shows can't be closed or lost: engine status, live prices, where orders go with a Switch button, kill switch, one-click toggle (from P-29), settings (from P-32), and a menu to add a widget or reset the layout. On the start screen it holds only the engine status and the kill switch.

- **Only what the engine says:** a click changes nothing on the bar until the engine reports the change; a failure is shown. While the engine isn't connected, live prices and where orders go read "unknown", and Switch and the kill switch are disabled. A click made then is refused, never sent later.
- **Where orders go** never changes by itself, and says why a chosen broker can't take orders: "Dhan sandbox: expired" in red while orders still go to it and are refused, "Paper trading: Dhan sandbox not set up" in amber while they go to paper instead. During a replay it reads "Replay", and Switch is disabled.
- **Live prices** is about the data source, Nuvama in the MVP, which is not shown as a broker: "Live prices" while you are logged in to it, "No live prices" with Log in while you are not (Broker login and secrets). Its tooltip and menu name Nuvama; Not set up names the `prism-engine secrets set` commands. A session that ends while the app is open brings one notification, for Nuvama or for the broker you chose, and for no other.
- **Narrow window:** the engine status shortens to its dot first, then "Add widget" to its icon; then the bar takes a second row. Where orders go, Switch, kill switch, Start and Log in are always shown in full.

**Widgets**

| Widget | Open at once | Shows |
| --- | --- | --- |
| Watchlist | Many | One named list at a time, up to 50 symbols; symbol, last price, change and % change, updating live |
| Chart | Many | One symbol (Chart and Chart trading sections) |
| Orders | One | Open orders |
| Positions | One | Positions with P&L |
| Trades | One | Today’s trades |

- **Default layout:** a watchlist on the left, a chart on the right, and orders, positions and trades as tabs below the chart.
- **Arrange:** drag a widget by its title to the edge of another to split, or onto it to make tabs; drag a divider to resize.
- **Add:** a new widget opens at the right edge, as wide as the other columns on average. Adding one that may only be open once, and is, brings it to the front instead.
- **Pop out:** a button on the title moves the widget into its own window, with its state kept. Closing that window puts it back where it was. Closing the main window closes the app.
- **Active chart:** the chart last clicked, on its title or anywhere in it, in any window. Choosing a symbol in any watchlist shows it there and in no other chart, and every watchlist marks the active chart’s symbol. With more than one chart open, a frame marks the active one. A new chart starts with the active one’s symbol and becomes active. When the active chart is closed, the first in the layout takes over. With no chart open, a watchlist’s symbols can’t be chosen.
- **Chart sync:** a menu in the bar, for the whole workspace, as in OpenAlgo; it needs two charts. With **Symbol** on, a chosen symbol shows in every chart; turning it on gives all of them the active one’s, or the first there is when that chart is blank, and turning it off changes none. It starts off. Crosshair, time range and interval join the menu with the chart widget.
- **Order pad:** at most one is open in the whole app, across all windows and charts, as in OpenAlgo; opening it again moves it to the new order. In the MVP it is the mini ticket, a pop-up and not a widget.
- **One engine connection** serves every widget and window.
- **Saved:** the layout, each chart’s symbol and which one is active, chart sync, each widget’s settings, and the pop-out windows are kept in `layout.json` in the OS data directory, so the workspace opens before the engine answers. Each window’s screen is saved with its place, because macOS counts positions from the corner of each screen; one whose screen is gone opens in the middle of the main one. A maximised or full-screen window comes back that way and remembers its normal size; macOS reports a maximised window as an ordinary one of that size. Ctrl-Cmd-F on macOS and F11 elsewhere enter and leave full screen, for any window. A file that can’t be read is kept as `layout.old.json` and the default layout opens. A widget that can be read only in part keeps the rest, and the file is copied there too. If the old file can’t be kept, it is not written over and changes are not saved. A widget this version doesn’t know keeps its place and its settings.
- Later: named layouts, a lock against accidental moves, and dragging a widget straight out of the window. Market depth and option chain widgets come after the MVP; many of each may be open.

**Watchlists**

- Create, rename, delete and reorder lists, from the menu on the list’s name; add symbols from search, remove the clicked one with Delete, drag to reorder. A name is unique, whatever its case, and has at most 40 characters.
- Each watchlist widget remembers its list. One that has none yet, or whose list was deleted, shows the first.
- Stored by the engine, so they survive a reinstall of the app. Every widget shows the engine’s lists: a change is seen once it is saved, and a failure is shown.
- **Change and % change** are since the previous trading day’s close. A replay does not give one, so a replayed symbol shows none. When the replay ends its price goes, unless a live one is known. The last prices stay, greyed, while the engine isn’t connected.
- **Starter lists:** the engine makes two, each once. “Futures”, with the current NIFTY and BANKNIFTY futures, comes with the first symbol list. “NIFTY 50” is put first at the first Nuvama login, as its stocks come from Nuvama’s ready-made index lists; if that call fails, the engine tries again at the next login or start. After that they are yours: Prism never changes a list, or makes one again that you deleted. A list of yours that already has the name is kept instead.
- **No prices for a symbol:** the app asks again for every symbol the engine refused when the symbol list changes (its `downloaded_at` in the `status`) or another symbol is replayed, and for those over the 500 of a connection when there is room. A symbol that is not in the symbol list, such as an expired contract, stays in its watchlist and says so. A symbol list that could not be downloaded is said above the rows.

**Settings:** default quantity per symbol (F&O in lots), SL limit offset in ticks, risk limits, one-click trading, engine address.

**Engine connection**

- **Finding it:** on launch the app asks `GET /health` on `127.0.0.1` who is there. A Prism engine is used; the API key is sent to nothing else. If another program holds the port the app says so and starts nothing. If nobody answers it starts the engine next to its own program (or the one given with `--engine`), with its own data directory and port.
- **Status in the bar:** starting, connected, reconnecting (tried every second) or not running. Not running gives the reason and a Start button; a crashed engine is not restarted by itself. An engine started by hand meanwhile is found within a second. One started by hand that goes away counts as not running after 10 s, and any engine that no longer answers after 30 s. If the app started that one, Start ends it and starts another.
- **Stopping it:** the app holds the other end of the stdin of the engine it started (hidden flag `--with-app`). When the app closes or crashes that pipe closes, and the engine saves its work and stops. Requests still open get 3 s. The last ticks then get 2 s, and the save the rest. On a normal close the app waits for all this, at most 10 s, and then ends an engine that hangs. An engine started by hand keeps running. While it is off, paper orders don’t fill, and a square-off it missed is done at its next start.
- **The key** is read from the keychain once per start of the app, after the engine has answered.
- **Symbols:** each widget says which symbols it needs; the app subscribes to all of them together and again after a reconnect.
- **Log:** the output of an engine the app started goes to `engine.log` in the data directory, the one before it to `engine.old.log`.

**Acceptance:** unit tests cover watchlist storage and the 50-symbol cap. App tests run without a screen on all three OSes in CI: the default layout is drawn, a widget pops out and returns with its state, a layout survives a restart, a watchlist changes only the active chart, or every chart with symbol sync on, the app connects to a stand-in engine, the start screen sends orders where you choose and asks about open orders, and the bar leads back to it, logs in to Nuvama and holds the kill switch.

## Storage and settings

All engine state lives in one SQLite file in the OS data directory (for example `~/.local/share/prism/prism.db`), reached through the `prism-store` crate (ADR-0002).

- **Library:** rusqlite with SQLite bundled, migrations by rusqlite_migration; the engine calls it through `spawn_blocking`.
- **Tables arrive with their ticket:** `candles` (behind the `CandleStore` trait) and `settings` in P-03, `instruments` in P-06, `history_coverage` in P-09, the paper broker's `paper_orders` and `paper_positions` in P-13, `watchlists` in P-24. Each is a new migration. There is no table of orders sent to other brokers (ADR-0004).
- **Encoding:** money and prices are `TEXT` holding the `Decimal` string; timestamps are `INTEGER` Unix milliseconds in UTC.
- **Settings:** `settings(key TEXT PRIMARY KEY, value TEXT)`, one JSON row per section (`risk`, `broker`, `trading`) read into a typed struct with defaults; a missing row means defaults, and new fields need no migration.
- **App layout:** `layout.json` beside the database, written by the app only; it holds no secret and no account id.
- **No config file:** the engine takes only `--port` (default 5005, fixed so broker redirect URLs stay valid) and `--data-dir`, plus the hidden flags `--with-app` (the app started it), `--watch` and `--record-dir` (development).

**Acceptance:** unit tests run migrations on a fresh database, round-trip `Decimal` and UTC values, and read defaults for a missing settings row.

## Broker login and secrets

You log in to each broker once each morning in your own browser; the engine catches the redirect, stores the session token in the OS keychain, and never sees your password or TOTP.

**Guided login**

1. The start screen shows each order broker as Logged in, Expired or Not set up; it and the bar show whether you are logged in to the data source.
2. Clicking Log in (Log in again, from the menu of a broker that is logged in) opens the broker’s login page in the default browser, with the engine’s local callback (`http://127.0.0.1:<port>/<broker>/callback`, OpenAlgo's path) as the redirect. Starting the login records a one-time pending login for that broker, valid for 10 minutes; the callback is accepted only while it exists, and the first login whose session is stored uses it up, so a redirect that arrives with no pending login can never write any broker's token. Starting another login replaces it, and a callback still completing the earlier one is refused. Nuvama's redirect does not say which login it belongs to, so if you start a second login and then finish in the first one's tab, that tab completes the second login. A callback that fails (no request id, one the broker rejects, or a session the keychain does not store) leaves the pending login in place, so a junk request from another page cannot spoil the login. The callback is accepted only as a page load: a request the browser marks with a `Sec-Fetch-Dest` other than `document` (an image, script, frame or `fetch` from another page) is refused. (Nuvama does not echo a `state` parameter, so the binding lives in the engine.) The running engine starts the login (`POST /api/v1/login/{broker}`) and keeps the pending login in memory only; `prism-engine login nuvama` calls that endpoint, opens the page it answers with and follows the login to its end, so the engine must be running.
3. You enter your user id, password and TOTP on the broker’s own page.
4. The engine receives the request id or token, completes the broker’s session calls (Nuvama: vendor session from `nuvama.api_key` and `nuvama.api_secret`, then the session for the request id), and stores the session in `nuvama.session_token`. A session for the account last used is stored at once. **Any other account, a first login included, is confirmed first**, because an older tab or another website could have sent its own request id: the engine holds the session in memory, neither stored nor used, and the app, or `prism-engine login nuvama` if you started it there, shows the account and asks whether to use it. In the app neither answer is preselected, and closing the question leaves Confirm account where Log in was, in the bar or on the start screen. While it waits, the app offers to open the page again or cancel. Only a yes stores it. A no, or no answer within the 10 minutes, drops it and leaves the current session as it was. If another callback replaces the held session while you are asked, your yes is refused and you are asked again. The confirmation needs the engine's API key, so no website can give it; the callback page only sends you back to the app or the terminal and never shows the account.
5. Data and orders start. An order broker becomes the active broker when you choose it on the start screen (Desktop app and watchlists).

**Dhan sandbox:** the sandbox client id and access token are pasted once into settings and kept until they expire. Until the app can take them (P-42), `prism-engine secrets set <owner>.<field>` stores them, and the engine reads them when it starts.

**Secrets**

- API keys, API secrets and session tokens live in the OS keychain (macOS Keychain, Windows Credential Manager, Linux Secret Service) under the service name `prism`.
- Nothing secret is written to config files, logs or SQLite; logs redact tokens.
- The app talks to the engine with a random local API key, created on first run and kept in the keychain.
- If the keychain is unavailable (for example a Linux session without Secret Service), the engine refuses to start and says what is missing and how to fix it, since without the keychain the app cannot get the local API key.
- Only the engine reads broker credentials from the keychain; it hands each broker adapter its own entries and nothing else. The desktop app reads only its local API key (`engine.api_key`).
- Secrets are reached through a `SecretStore` trait: a keychain implementation (`keyring` crate) and an in-memory one for unit tests. Accounts are named `<owner>.<field>`, for example `engine.api_key`, `dhan_sandbox.client_id`, `dhan_sandbox.access_token`, `nuvama.session_token`.
- The local API key is 32 random bytes from the OS, base64url-encoded, checked in constant time. The desktop app reads it from the same keychain entry through the shared secrets crate.
- Secrets in memory are wrapped in `secrecy::SecretString`, so `Debug` and `Display` are redacted.
- `prism-engine secrets set <name>` reads the value from stdin with echo off (never from an argument); `secrets list` shows names only; `secrets delete <name>` removes one.
- The keychain is the laptop's (ADR-0003). A headless VPS in Phase 2 needs another `SecretStore` backend and another way for the app to get the key.

**Expiry:** a 401 from a broker to a call made with the session (not to a login call, which does not use it) marks it Expired, stops new orders to it, and prompts you to log in again. A late 401 to a session you have since replaced does not end the new one.

**Acceptance:** unit tests cover callback parsing for each broker, refusal of a callback with no pending login, a stale one or a second one, token redaction in logs, and the Expired transition on 401.

## Engine API

The engine listens on `127.0.0.1` only, takes the local API key in an `x-api-key` header, and keeps OpenAlgo's request shapes for order endpoints so webhooks can use them in Phase 2.

**REST**

| Method | Path | Does |
| --- | --- | --- |
| GET | `/health` | Who is there, without the API key: `name` (`prism-engine`) and `version` (feed status from P-39) |
| POST | `/api/v1/placeorder` | Place an order (OpenAlgo body) |
| POST | `/api/v1/modifyorder` | Change price, trigger or quantity (OpenAlgo body plus `broker`) |
| POST | `/api/v1/cancelorder` | Cancel one order (OpenAlgo body plus `broker`), also while the kill switch is on |
| GET | `/api/v1/orderbook` | Today's orders at the active broker (or paper) |
| GET | `/api/v1/tradebook` | Today's fills at the active broker (or paper), one row per filled order |
| GET | `/api/v1/positionbook` | Positions with realised and unrealised P&L, and the day total, at the active broker (or paper) |
| GET | `/api/v1/history` | Candles for instrument, timeframe and range (from P-09) |
| GET | `/api/v1/search` | Symbol search (from P-06) |
| GET, PUT | `/api/v1/watchlists` | Read and save all watchlists (P-24) |
| GET, PUT | `/api/v1/settings` | Risk limits, active broker, paper mode (trading settings from P-32) |
| GET, POST | `/api/v1/killswitch` | Read the kill switch; turn it on or off (`halt`, and `halts` to turn off only the time you saw) |
| POST | `/api/v1/replay` | Start, play, pause, step, set speed, stop (from P-12) |
| GET | `/api/v1/replay` | How the replay stands, and the days an instrument can be replayed on |
| GET | `/api/v1/brokers` | Every broker: name, login state, whether you log in in the browser, and what it can do (P-21) |
| POST | `/api/v1/login/{broker}` | Start a broker's login: record the pending login, answer with the login page (Nuvama from P-07) |
| GET | `/api/v1/login/{broker}?login_id=…` | How far a started login has come: `waiting`, `confirm` (with the account to confirm and the one stored) or `done` |
| POST | `/api/v1/login/{broker}/confirm` | Use the account you were shown, or decline it |
| GET | `/{broker}/callback` | Login redirect target (Nuvama from P-07) |

**Order requests** (P-19)

- `action` may be lowercase, as in OpenAlgo. `pricetype` and `product` are required on `placeorder`: OpenAlgo takes a missing one for MARKET and MIS, and Prism does not guess what to trade.
- Quantities and prices may be JSON numbers, as OpenAlgo sends them, or strings. An empty string counts as left out, except for `placeorder`'s `quantity`. A quantity that is not a whole number is refused, never cut down.
- `modifyorder` needs `orderid`, `broker` and at least one of `price`, `trigger_price` and `quantity`; one left out keeps its value. A price of 0 means "does not apply", as in OpenAlgo, and is refused where the order type needs that price; so is a price the order type does not have. The other OpenAlgo fields (`symbol`, `exchange`, `action`, `product`, `pricetype`) are optional, but one that differs from the order is refused with `invalid_request`: only price, trigger price and quantity can change.
- A modify checks the kill switch again after reading the order book, just before it is sent.
- An order that is no longer open cannot be cancelled again: `order_not_open`. (OpenAlgo's docs call that a success.)

**Trade book:** one row per order with a fill: instrument, side, product, filled quantity, average price, trade value (to the paisa) and the time, newest first. OpenAlgo has one row per fill; the MVP has no partial fills, so for paper it is the same. The rows come from the order book, whose orders now say when they last changed (`updated_at`), so Dhan needs no second request. Dhan's times come with P-14.

**Brokers** (P-21): `data` has one row per broker, in display order: `broker` (its id), `name`, `session` (as in the `/ws` `status`), `browser_login` (whether you log in to it in the browser, with `POST /api/v1/login/{broker}`; until its API key and secret are stored, that answers `broker_not_set_up`) and `capabilities` (`live_data`, `history`, `orders`, `sandbox`, `order_updates`). No broker is asked, so a Dhan token that has run out reads as `logged_in` until a call with it is refused. It holds no secret and no account id.

**Settings:** `GET` answers with `risk` (the four limits) and `broker` (`active`, `paper_mode`, and `orders_to`, where orders go now, replay aside: paper while the active broker is logged out). `PUT` takes any part of those, except `orders_to`, plus `confirm`. Everything is checked before anything changes; an unknown field and a limit that is not above zero are refused. A new limit is saved first and applies from the next order or modify, without a restart.

**Watchlists** (P-24): `data` has `revision` and `lists`, each with `id`, `name` and `symbols` (`exchange` and `symbol`), all in order. `PUT` takes the same and replaces every list: a list without an `id` is new, one left out is deleted. `revision` must be the one last read, which goes up with each change; otherwise nothing is saved and the answer is `watchlists_changed`. An id is never used again. A symbol need not be in the symbol master, so an expired contract does not block a save. More than 50 symbols in a list, one symbol twice, and an empty, long or repeated name are refused with `invalid_request`.

**WebSocket** at `/ws` (P-20), on the engine's port with the `x-api-key` header, so a web page can't open it (a browser cannot send the header). All messages are JSON with a `type`. OpenAlgo's separate port, login message and price modes are not copied.

- The client sends `{"action":"subscribe","symbols":[{"exchange":"NSE","symbol":"INFY"}]}`, or `unsubscribe`. The answer lists the symbols now subscribed and those `refused` with a code, so one expired contract doesn't stop a watchlist. A connection may hold 500 symbols. A message that can't be read gets the error shape below with a `type` of `error`, and the connection stays open.
- Subscribing asks Nuvama for the symbol at once, not at the next 15 s check, and answers with its last known price if there is one. If none is known, or the symbol was not subscribed, a first price follows as a `tick` for a Nifty 500 stock (see Live ticks).

| `type` | Sent | Holds |
| --- | --- | --- |
| `tick` | A subscribed symbol trades | `instrument`, `ltp`, `volume` (the day's; null if not known, as in the last known or first price after subscribing), `time`, `previous_close` (null if not known, as in a replay), `replay` |
| `candle` | A 1m candle of a subscribed symbol finishes, after its ticks | `instrument`, `replay`, and `candle` as a history row |
| `order` | An order changes, at the broker orders go to | `data`: the whole order, as a row of the order book |
| `position` | Positions or P&L change, at most once a second | `broker`, `data` and `total`, as the position book |
| `risk` | The kill switch changes, or an order or modify goes over a limit | `event` of `kill_switch` with `halted` and `halts`, or `limit` with `limit`, `value`, `cap`, `instrument` and `message` |
| `status` | On connecting, and within a second of a change | `feed` (`idle`, `connected`, `reconnecting`), `orders_to`, `active` and `paper_mode` (the saved choice, as in the settings), `books`, `halted`, `halts` (how often the kill switch was turned on since the engine started), `replay` (`state`, `instrument`, `date`, `speed`; only `state`, `off`, without one), `brokers` (each `broker` and its `session`: `logged_in`, `expired` or `not_set_up`), `symbols` (`count`, `downloaded_at`, which is null without a list, and the last download's `error`), and `watchlists` (their revision) |

- `order`, `position`, `risk` and `status` go to every connection. `books` is a number that changes when orders go to another broker or another replay starts or ends. The client then reads the books again: changes made before that `status` are not sent, and nothing of the new broker comes before it.
- While a replay runs, its instrument's ticks and candles come from the replay only, with `replay` true. The others stay live.
- The engine never waits for a client. One that falls behind misses old ticks. If it misses any other message, or takes over 10 s to accept one, the engine closes the connection. It closes every connection if it loses a risk event itself. Either way the client connects again, subscribes and reads the books.
- Positions are read after an order change and every 15 s, only while a client is connected. In between they are valued at new prices without asking the broker.

**Errors:** every error returns `{"status":"error","code":"…","message":"…"}` with codes such as `risk_limit`, `kill_switch`, `broker_rejected`, `broker_expired`, `broker_not_active`, `invalid_request` (also for a body that cannot be read), `order_not_found`, `order_not_open`, `open_orders`, `halted_again`, `not_logged_in`, `unknown_broker`, `unknown_symbol`, `not_tradable`, `market_closed`, `no_candles`, `no_replay`, `login_ended`, `login_changed`, `watchlists_changed`, `not_saved` (the broker choice is made, but only until the engine stops).

**Acceptance:** unit tests cover request parsing, the API key check and the error codes for each endpoint.

## Testing and release

Every crate ships with unit tests that run in CI on each push, and each version tag builds installers for Windows, macOS and Linux on GitHub Releases.

**Testing**

- Unit tests only, per the decision log; each spec section lists its acceptance tests.
- Broker adapters are tested against recorded JSON responses saved under `testdata/`, never against live APIs in CI.
- CI runs `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` for the workspace, and builds and tests the app, on Linux, macOS and Windows, on latest stable Rust with no toolchain pin. `main` requires these checks to pass before a merge.
- Before each release, a manual checklist run on a trading day: log in, chart live, place and drag each order type on paper and in the Dhan sandbox.

**Release**

- A `v*` tag builds the engine and app together: `.dmg` for macOS, `.msi` for Windows, AppImage for Linux.
- The app bundles the engine and starts it on launch, unless one is running.
- Installers are unsigned in the MVP, so macOS and Windows show a warning on first open; the README says how to allow it.
- Each release lists its changes and the OpenAlgo commit its broker mappings come from.

## Out of scope and risks

**Not in the MVP:** live orders, charges and net P&L, the daily loss limit and the automatic kill switch, the VPS and static IP, Kite, Nuvama orders, Dhan data, market depth, option chain, named layouts, drawing tools, strategies, backtesting, webhooks, alerts, the tax ledger, partial fills, a merged order book across brokers, several accounts or one window per broker, signed installers, and the DuckDB candle store (added with backtesting in Phase 2, or once candles pass about 50 million rows).

**Risks**

| Risk | Effect | Mitigation |
| --- | --- | --- |
| Nuvama’s charts endpoint is unofficial and may change | No new history | Stored candles keep working; in Phase 2 the active broker supplies its own data |
| Nuvama API Connect is free only for a first year | Data cost appears later | Same Phase 2 change; check the plan’s end date in the API Connect dashboard |
| GPUI is still 0.x | Breaking upgrades | Pin GPUI Kit to 1.x and commit `Cargo.lock` |
| Unit tests alone miss UI and timing bugs in chart trading | Wrong order on the chart | The manual pre-release checklist; paper and sandbox only in the MVP |
| P&L leaves out charges | Paper results look better than real ones | The app labels P&L as before charges; the broker's contract note has the real costs |
| Unsigned installers | OS warnings scare users | README steps; signing in Phase 2 |

The work is broken into tickets: Tickets

# Prism MVP tickets

36 tickets in six milestones, in build order; each names the spec section it implements and the tickets it waits on.

## M1 · Foundations

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-01 | Rename crates to `prism-*`, update README and NOTICE | Overview | — | To do |
| P-02 | Broker plugin model: capability flags, `HistorySource` trait, `modify_order`, `OrderUpdate` stream, client order ids | Broker plugins and picker; Orders | P-01 | To do |
| P-03 | SQLite storage with migrations: instruments, candles, orders, fills, watchlists, settings; candles behind a CandleStore trait | Symbol master; Nuvama data | P-01 | To do |
| P-04 | OS keychain secrets module and local API key | Broker login and secrets | P-01 | To do |
| P-05 | Broker picker: data and order slots, switch without restart, paper as an order broker | Broker plugins and picker | P-02 | To do |
| P-34 | CI: fmt, clippy, tests, build on Windows, macOS, Linux | Testing and release | P-01 | To do |

## M2 · Data

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-06 | Symbol master: Nuvama and Dhan loaders, join on exchange token, flags, search | Symbol master | P-03 | To do |
| P-07 | Nuvama guided login: vendor session, request id, token stored in keychain | Broker login and secrets | P-04 | To do |
| P-08 | Nuvama live ticks: subscribe, reconnect with backoff, 30 s stall check | Nuvama data | P-02, P-07 | To do |
| P-09 | Nuvama history: 60 days 1m and 5 years daily, gap fill, fallback warning | Nuvama data | P-03, P-07 | To do |
| P-10 | Feed bus and latest-price map | Feed bus, candles and replay | P-02 | To do |
| P-11 | Candle builder: 1m from ticks, any N minutes from 1m, daily | Feed bus, candles and replay | P-10, P-03 | To do |
| P-12 | Replay engine: pick a session, 1× to 60×, pause, step, synthetic ticks | Feed bus, candles and replay | P-11 | To do |

## M3 · Orders, risk and P&L

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-13 | Paper broker v2: resting orders, trade-through fills, SL and SL-M triggers, market fills, restart recovery, day reset | Orders | P-10, P-03 | To do |
| P-14 | Dhan sandbox adapter: modify, order-book polling for updates, security id from the symbol master | Orders | P-02, P-06 | To do |
| P-15 | Risk limits: order value, quantity in shares or lots, daily loss | Risk limits and kill switch | P-13 | To do |
| P-16 | Kill switch: manual and automatic, cancels and exits allowed, 09:00 reset | Risk limits and kill switch | P-15 | To do |
| P-17 | Charges: dated Dhan rate file, per-fill breakdown for four segments | Charges and P&L | P-13 | To do |
| P-18 | P&L: realised, unrealised, gross, charges, net, day total; fills stored for the tax ledger | Charges and P&L | P-17 | To do |

## M4 · Engine API

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-19 | REST endpoints and error codes | Engine API | P-05, P-13, P-15 | To do |
| P-20 | WebSocket `/ws`: tick, candle, order, position, risk, status | Engine API | P-10, P-13 | To do |
| P-21 | Login callback routes for Nuvama and Dhan | Broker login and secrets | P-07 | To do |

## M5 · Desktop app

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-22 | App shell: fixed layout, engine connection, start the bundled engine | Desktop app and watchlists | P-19 | To do |
| P-23 | Toolbar: broker status, mode, kill switch, one-click toggle | Desktop app and watchlists | P-22 | To do |
| P-24 | Watchlists: named tabs, 50-symbol cap, search to add, reorder | Desktop app and watchlists | P-22, P-06 | To do |
| P-25 | Chart core: candles, axes, crosshair, pan and zoom, live updates, load more history | Chart | P-22, P-20 | To do |
| P-26 | Timeframe picker with custom minutes | Chart | P-25, P-11 | To do |
| P-27 | `prism-indicators` crate and panes: volume, SMA, EMA, VWAP, RSI, MACD | Chart | P-25 | To do |
| P-28 | Order lines, position line, fill markers | Chart trading | P-25, P-20 | To do |
| P-29 | Click to order: side rules, modifiers, mini ticket, one-click mode, market buttons | Chart trading | P-28 | To do |
| P-30 | Drag to modify, × to cancel, exit position | Chart trading | P-28 | To do |
| P-31 | Bottom panel: open orders, positions with net P&L, trades | Desktop app and watchlists | P-22, P-18 | To do |
| P-32 | Settings: default quantity, SL offset, risk limits, broker picker | Desktop app; Broker plugins | P-22, P-05 | To do |
| P-33 | Replay controls and REPLAY banner | Feed bus, candles and replay | P-12, P-25 | To do |

## M6 · Release

| ID | Ticket | Spec | Depends on | Status |
| --- | --- | --- | --- | --- |
| P-35 | Installers on each tag: .dmg, .msi, AppImage, engine bundled | Testing and release | P-34, P-22 | To do |
| P-36 | Pre-release checklist and README install steps | Testing and release | P-35 | To do |

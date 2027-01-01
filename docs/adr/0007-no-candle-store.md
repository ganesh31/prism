# Candles are not stored

Until now the engine kept every candle it read or built in SQLite. Charts could then open without a login, past sessions could be replayed, and Phase 2 was to backtest on them. From 1 Jan 2027 the engine stores no candles: each chart is answered from Nuvama, and replay is taken out (P-45).

Nuvama answers a page of about 1,500 candles in 0.1 to 0.3 s and has more than we stored: about three months of 1m and 5m candles, a year of 15m, and daily ones from 2009 or earlier. A copy of our own has to be kept in step with it: gaps filled, and a rule for which candle wins when ticks built one too.

## Consequences

- Charts need a Nuvama login and a network. Without them a chart is blank, or keeps what it has.
- Replay was the only way to trade on a chart after hours. Paper takes no orders from the close until 09:00 on the next trading day.
- Candles already stored are deleted by the migration, and 1m ones older than about three months can't be had from Nuvama again. Backtesting will need a store again and another source for old 1m candles, and starts with nothing saved.
- The engine builds no candles from ticks. The app moves the newest one, and Nuvama's replaces it when it ends.

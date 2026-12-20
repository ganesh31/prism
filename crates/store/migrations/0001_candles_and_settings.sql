-- Money and prices are TEXT holding the Decimal string; times are INTEGER
-- Unix milliseconds in UTC (docs/adr/0002).

CREATE TABLE candles (
    instrument TEXT    NOT NULL,  -- "NSE:INFY"
    timeframe  TEXT    NOT NULL,  -- "1m" or "1D"
    time       INTEGER NOT NULL,  -- bar start, UTC ms
    open       TEXT    NOT NULL,
    high       TEXT    NOT NULL,
    low        TEXT    NOT NULL,
    close      TEXT    NOT NULL,
    volume     INTEGER NOT NULL,
    PRIMARY KEY (instrument, timeframe, time)
) WITHOUT ROWID;

-- One JSON row per section ("risk", "picker", "trading"); a missing row
-- means that section's defaults.
CREATE TABLE settings (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) WITHOUT ROWID;

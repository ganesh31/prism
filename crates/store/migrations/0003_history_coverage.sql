-- What the broker's history has filled in without a hole, so a later open
-- fetches only the gap. The candles alone cannot say: one built from ticks
-- may follow minutes that were never fetched.

CREATE TABLE history_coverage (
    instrument TEXT    NOT NULL,  -- "NSE:INFY"
    timeframe  TEXT    NOT NULL,  -- "1m" or "1D"
    from_time  INTEGER NOT NULL,  -- filled from here, UTC ms
    last_time  INTEGER NOT NULL,  -- to this bar's start; it is fetched again
    PRIMARY KEY (instrument, timeframe)
) WITHOUT ROWID;

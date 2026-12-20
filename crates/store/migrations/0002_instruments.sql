-- The symbol master (docs/SPEC.md, Symbol master): replaced whole, in one
-- transaction, after each download. Prices are TEXT Decimals; dates are
-- TEXT YYYY-MM-DD (IST calendar dates); times are UTC ms.

CREATE TABLE instruments (
    exchange         TEXT    NOT NULL,  -- "NSE", "NFO", "NSE_INDEX"
    symbol           TEXT    NOT NULL,  -- OpenAlgo format, "NIFTY29DEC26FUT"
    name             TEXT    NOT NULL,
    exchange_token   TEXT    NOT NULL,
    isin             TEXT,
    kind             TEXT    NOT NULL,  -- index, equity, future, option
    expiry           TEXT,
    strike           TEXT,
    option_type      TEXT,              -- CE or PE
    lot_size         INTEGER NOT NULL,
    tick_size        TEXT    NOT NULL,
    nuvama_token     TEXT,
    dhan_security_id TEXT,
    PRIMARY KEY (exchange, symbol)
) WITHOUT ROWID;

-- When the stored copy was downloaded; one row, written with the table.
CREATE TABLE symbol_master (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    downloaded_at INTEGER NOT NULL
);

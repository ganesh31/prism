-- The paper broker's own order book and positions (docs/adr/0004: a
-- broker's book is the record, and paper is a broker). Prices are TEXT
-- Decimals, times UTC ms, dates TEXT YYYY-MM-DD (IST calendar dates).

CREATE TABLE paper_orders (
    id              TEXT    PRIMARY KEY NOT NULL,
    tag             TEXT    UNIQUE,     -- NULL on orders Prism makes itself
    exchange        TEXT    NOT NULL,
    symbol          TEXT    NOT NULL,
    side            TEXT    NOT NULL,
    quantity        INTEGER NOT NULL,
    order_type      TEXT    NOT NULL,
    product         TEXT    NOT NULL,
    price           TEXT,
    trigger_price   TEXT,
    strategy        TEXT,
    status          TEXT    NOT NULL,
    triggered       INTEGER NOT NULL,   -- 1 once an SL or SL-M has triggered
    filled_quantity INTEGER NOT NULL,
    average_price   TEXT,
    reason          TEXT,
    placed          INTEGER NOT NULL,
    changed         INTEGER NOT NULL    -- for a fill, when its P&L counts
);

CREATE INDEX paper_orders_placed ON paper_orders (placed);

CREATE TABLE paper_positions (
    exchange      TEXT    NOT NULL,
    symbol        TEXT    NOT NULL,
    product       TEXT    NOT NULL,
    net_quantity  INTEGER NOT NULL,     -- negative when short
    average_price TEXT    NOT NULL,
    realized_pnl  TEXT    NOT NULL,     -- of the day last traded
    last_price    TEXT,
    traded        TEXT    NOT NULL,     -- the day of the last fill
    PRIMARY KEY (exchange, symbol, product)
) WITHOUT ROWID;

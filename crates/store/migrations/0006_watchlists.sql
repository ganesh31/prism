-- Watchlists (docs/SPEC.md, Desktop app and watchlists). Ids are never
-- given out again, so a widget can't find another list under its old one.

CREATE TABLE watchlists (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    name     TEXT    NOT NULL,
    position INTEGER NOT NULL
);

CREATE TABLE watchlist_symbols (
    watchlist INTEGER NOT NULL REFERENCES watchlists (id) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    exchange  TEXT    NOT NULL,
    symbol    TEXT    NOT NULL,
    PRIMARY KEY (watchlist, position),
    UNIQUE (watchlist, exchange, symbol)
) WITHOUT ROWID;

-- One row: how often the lists were saved, and which starter lists were
-- made. A starter list is made once, also if you delete it.
CREATE TABLE watchlists_state (
    one      INTEGER PRIMARY KEY CHECK (one = 1),
    revision INTEGER NOT NULL,
    futures  INTEGER NOT NULL,
    nifty50  INTEGER NOT NULL
);

INSERT INTO watchlists_state VALUES (1, 0, 0, 0);

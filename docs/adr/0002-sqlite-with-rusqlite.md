# SQLite through rusqlite, bundled

Engine storage is one SQLite file reached through a `prism-store` crate built on rusqlite with the `bundled` feature and rusqlite_migration, called from async code through `spawn_blocking`. We picked it over sqlx because Prism has one local user and little write traffic, so native async buys nothing, while sqlx's compile-time query checks need a database at build time and its runtime is heavier; bundling SQLite removes any system dependency on Windows and macOS installs.

## Consequences

- Money is stored as `TEXT` holding the `Decimal` string and times as `INTEGER` UTC milliseconds, never `REAL`.
- Candles sat behind a `CandleStore` trait until 1 Jan 2027; they are no longer stored ([ADR-0007](0007-no-candle-store.md)).
- Each table is added by the ticket that first uses it, as its own migration.

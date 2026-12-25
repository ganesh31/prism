# The broker's order book is the record

Supersedes [ADR-0001](0001-engine-owned-order-ids.md).

Prism keeps no order book of its own: orders, positions and trades are read from the active broker's books, as OpenAlgo does, and an order is named by `(broker, orderid)` with the broker's own id. We chose this over the engine-owned book of ADR-0001 because a second book has to be reconciled with the broker's forever: orders placed outside Prism (the broker's own app) would need importing and new ids, every update would need matching to an engine id, and the two books can disagree after a crash. The broker already holds the truth; Prism shows it.

## Consequences

- Each new order still gets a UUIDv7 **order tag**, sent to the broker where it takes one (Dhan `correlationId`). The broker holds it on the order; the engine never stores it. After a network error the adapter looks the order up by its tag before retrying, so a retry never places a second order. Paper, being a broker, stores the tag on its own orders, so its dedupe survives a restart.
- If a place request fails and the tag lookup cannot say whether the order exists, `placeorder` answers `"status": "unknown"` with the tag and does not retry; the order shows in the next poll if it was placed.
- Orders placed outside Prism appear in the order book like any other and can be modified and cancelled from Prism.
- To turn polls into `order` events, the engine keeps the last poll of each broker's book in memory only. It is never saved and is fetched again after a restart or reconnect.
- From Phase 2, fills are saved to SQLite for the tax ledger, because a broker's trade book only covers today.
- The paper broker is a broker: it keeps its own book, saved to SQLite from P-13.
- Risk limits on order value and quantity are checked on each order and modify; the daily loss limit (Phase 2) uses the broker's own positions.
- Prism shows one broker's book at a time (ADR-0005); a merged book across brokers is Phase 2.

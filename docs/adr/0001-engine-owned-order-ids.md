# The engine owns every order id

**Status:** superseded by [ADR-0004](0004-broker-order-book-is-the-record.md) on 20 Dec 2026.

The OMS creates a UUIDv7 client order id before it calls any broker, and that is the order id the API and the app use; the broker's own id is stored alongside once the broker acknowledges. We chose this over exposing broker order ids because the spec needs four things a broker id cannot give: an order visible in `pending` before the broker answers, a modify that keeps the same id, retries that never place a second order, and orders left at an old broker staying visible after the order slot switches.

## Consequences

- `placeorder` accepts an optional `client_order_id`, an addition to OpenAlgo's body; a repeated id returns the existing order.
- Adapters pass the id through where the broker supports one (Dhan `correlationId`) and look the order up by it after a network error before retrying.
- Every order record carries `(broker_id, broker_order_id)`, so one order book holds orders from every broker.

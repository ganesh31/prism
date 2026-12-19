# prism

An open-source trading platform for Indian markets: a Rust engine that talks
to your brokers, and a fast desktop app built with
[GPUI Kit](https://github.com/longbridge/gpui-kit). Inspired by
[OpenAlgo](https://github.com/marketcalls/openalgo) and Longbridge Pro.

> "prism" is a working name.

## Why two parts

Indian brokers accept API orders only from a whitelisted static IP. So the
**engine** runs on a VPS with that IP and holds the broker sessions, and the
**desktop app** connects to it from any laptop.

```
desktop app (GPUI) ──REST/WS──▶ engine (VPS) ──▶ Dhan / Kite / paper
```

## Layout

| Path | What it is |
|---|---|
| `crates/core` | Instruments, orders, positions, ticks. Decimal money only. |
| `crates/broker` | `ExecutionBroker` and `MarketData` traits, kept separate so one paid data feed can drive orders on another broker. |
| `crates/broker-dhan` | DhanHQ v2: orders, positions, sandbox switch. |
| `crates/broker-kite` | Kite Connect v3: orders and positions (free Personal plan). |
| `crates/oms` | Risk limits, kill switch, paper broker with P&L accounting. |
| `crates/engine` | `prism-engine` binary with an OpenAlgo-style `/api/v1`. |
| `apps/desktop` | GPUI Kit client (separate Cargo project). |

## Run the engine (paper mode)

```sh
cp config.example.toml config.toml
TD_API_KEY=devkey cargo run -p td-engine -- config.toml

curl -X POST localhost:5005/api/v1/placeorder -H 'content-type: application/json' -d '{
  "apikey":"devkey","strategy":"test","symbol":"INFY","exchange":"NSE",
  "action":"BUY","pricetype":"LIMIT","product":"MIS","quantity":"10","price":"1500"}'
curl localhost:5005/api/v1/positionbook -H 'x-api-key: devkey'
```

Endpoints: `GET /health`, `POST /api/v1/placeorder`, `GET /api/v1/orderbook`,
`GET /api/v1/positionbook`, `POST /api/v1/killswitch` (`{"halt": true}`).

To trade through a broker, set `broker.execution` to `dhan_sandbox`, `dhan`
or `kite` and export `DHAN_CLIENT_ID`/`DHAN_ACCESS_TOKEN` or
`KITE_API_KEY`/`KITE_ACCESS_TOKEN`. Keep `bind` on localhost and reach the
engine over an SSH tunnel or WireGuard.

## Run the desktop app

```sh
cd apps/desktop
TD_ENGINE_URL=http://127.0.0.1:5005 cargo run
```

Needs the latest stable Rust. On Linux, install the packages listed in
`.github/workflows/ci.yml`.

## Tests

```sh
cargo test --workspace
```

## License

AGPL-3.0-only. Broker mappings are adapted from OpenAlgo (also AGPL-3.0);
see [NOTICE](NOTICE).

This software places real orders when connected to a broker. Use paper mode
first. It is not investment advice.
